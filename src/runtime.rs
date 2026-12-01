//! What Brewless asks of an application's own containers: run the release commands, run one
//! command, and say how it is doing.
//!
//! A command runs as the application's own executable with the command's arguments, in the
//! application's directory and without a shell. What it prints and how it ends is the answer.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use laravel::process::Process;
use laravel::time::ToSpan;

use crate::config::{DESTRUCTIVE, NEVER_ENDING, OPS_TIME_LIMIT};

/// What a command printed is cut off here, as the PHP package does.
pub const OUTPUT_LIMIT: usize = 100_000;

/// A command that ran: how it ended and what it printed, standard output and standard error in
/// the order they were written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ran {
    pub exit_code: i32,
    pub output: String,
}

/// Why a command could not be started.
#[derive(Debug)]
pub enum Failed {
    /// The line does not split into arguments.
    Split(SplitError),
    /// The executable could not be found or started, or the command took too long.
    Process(laravel::Error),
}

/// A quote that never closes, or a backslash with nothing behind it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitError {
    UnclosedQuote,
    TrailingBackslash,
}

/// The command as the application's own console knows it: Brewless sends commands the way a
/// Laravel PHP project writes them, so a leading `php artisan` (or `artisan`) is dropped.
#[must_use]
pub fn without_artisan(command: &str) -> &str {
    let command = command.trim();

    for prefix in ["php artisan", "./artisan", "artisan"] {
        if let Some(rest) = command.strip_prefix(prefix)
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            return rest.trim_start();
        }
    }

    command
}

/// The name of a command: its first word.
#[must_use]
pub fn name_of(command: &str) -> &str {
    without_artisan(command).split_whitespace().next().unwrap_or_default()
}

/// Whether a command never ends by itself.
#[must_use]
pub fn never_ends(name: &str) -> bool {
    NEVER_ENDING.contains(&name)
}

/// Whether a command throws data away.
#[must_use]
pub fn destroys(name: &str) -> bool {
    DESTRUCTIVE.contains(&name)
}

/// Split a command line into arguments the way a shell would, without being one: single quotes
/// keep everything, double quotes keep everything but `\"`, `\\`, `\$` and `` \` ``, a backslash
/// outside quotes keeps the next character. Nothing is expanded: no variables, no globs, no pipes.
///
/// # Errors
///
/// Fails on a quote that never closes and on a backslash at the very end.
pub fn split(command: &str) -> Result<Vec<String>, SplitError> {
    let mut arguments = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut characters = command.chars();

    while let Some(character) = characters.next() {
        match character {
            '\'' => {
                started = true;
                loop {
                    match characters.next() {
                        Some('\'') => break,
                        Some(quoted) => current.push(quoted),
                        None => return Err(SplitError::UnclosedQuote),
                    }
                }
            }
            '"' => {
                started = true;
                loop {
                    match characters.next() {
                        Some('"') => break,
                        Some('\\') => match characters.next() {
                            Some(escaped @ ('"' | '\\' | '$' | '`')) => current.push(escaped),
                            Some(other) => {
                                current.push('\\');
                                current.push(other);
                            }
                            None => return Err(SplitError::UnclosedQuote),
                        },
                        Some(quoted) => current.push(quoted),
                        None => return Err(SplitError::UnclosedQuote),
                    }
                }
            }
            '\\' => {
                started = true;
                current.push(characters.next().ok_or(SplitError::TrailingBackslash)?);
            }
            space if space.is_whitespace() => {
                if started {
                    arguments.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            other => {
                started = true;
                current.push(other);
            }
        }
    }

    if started {
        arguments.push(current);
    }

    Ok(arguments)
}

/// The arguments the application's executable gets for a command. It never asks a question.
///
/// # Errors
///
/// Fails when the line does not split into arguments.
pub fn arguments(command: &str) -> Result<Vec<String>, SplitError> {
    let mut arguments = split(without_artisan(command))?;

    if !arguments
        .iter()
        .any(|argument| argument == "--no-interaction" || argument == "-n")
    {
        arguments.push("--no-interaction".to_owned());
    }

    Ok(arguments)
}

/// Run one console command of the application and wait for it.
///
/// # Errors
///
/// Fails when the line does not split, when the executable cannot be started and when the
/// command takes longer than an ops request may.
pub async fn run(command: &str) -> Result<Ran, Failed> {
    let arguments = arguments(command).map_err(Failed::Split)?;
    let executable = std::env::current_exe().map_err(|error| Failed::Process(laravel::Error::from(error)))?;

    let printed = Arc::new(Mutex::new(Vec::<u8>::new()));
    let sink = Arc::clone(&printed);

    let mut line = vec![executable.into_os_string()];
    line.extend(arguments.into_iter().map(Into::into));

    let result = Process::new(line)
        .timeout(i64::try_from(OPS_TIME_LIMIT).unwrap_or(900).seconds())
        .quietly()
        .on_output(move |output| {
            sink.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend_from_slice(output.bytes());
        })
        .run()
        .await
        .map_err(Failed::Process)?;

    let output = String::from_utf8_lossy(&printed.lock().unwrap_or_else(PoisonError::into_inner)).into_owned();

    Ok(Ran {
        // Ended by a signal: there is no code, and it did not end well.
        exit_code: result.exit_code().unwrap_or(-1),
        output: limit(&output),
    })
}

/// Cut what was printed off at [`OUTPUT_LIMIT`] characters, with `...` behind it, as Laravel's
/// `Str::limit` does.
#[must_use]
pub fn limit(output: &str) -> String {
    match output.char_indices().nth(OUTPUT_LIMIT) {
        Some((end, _)) => format!("{}...", output[..end].trim_end()),
        None => output.to_owned(),
    }
}

/// Seconds with two decimals, as the PHP package reports them.
#[must_use]
pub fn seconds(elapsed: Duration) -> f64 {
    (elapsed.as_secs_f64() * 100.0).round() / 100.0
}

/// This moment as ISO 8601 in UTC: `2026-12-01T20:15:00+00:00`.
#[must_use]
pub fn now() -> String {
    iso8601(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs()),
    )
}

/// Seconds since 1970 as ISO 8601 in UTC, the shape of Carbon's `toIso8601String()`.
#[must_use]
pub fn iso8601(timestamp: u64) -> String {
    let days = timestamp / 86_400;
    let rest = timestamp % 86_400;

    // Howard Hinnant's days-to-civil, for dates from 1970 on.
    let shifted = days + 719_468;
    let era = shifted / 146_097;
    let day_of_era = shifted % 146_097;
    let year_of_era = (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);

    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}+00:00",
        rest / 3_600,
        rest % 3_600 / 60,
        rest % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(command: &str) -> Vec<String> {
        split(command).unwrap()
    }

    #[test]
    fn words_are_split_on_whitespace() {
        assert_eq!(words("migrate --force"), ["migrate", "--force"]);
        assert_eq!(words("  migrate \t --force  "), ["migrate", "--force"]);
        assert!(words("   ").is_empty());
    }

    #[test]
    fn quotes_keep_words_together() {
        assert_eq!(
            words(r#"mail:send --subject="Hello there" 'a b' c"#),
            ["mail:send", "--subject=Hello there", "a b", "c"]
        );
        assert_eq!(words(r#"say "it's" 'a "quote"'"#), ["say", "it's", r#"a "quote""#]);
        assert_eq!(words(r#"say "" ''"#), ["say", "", ""]);
    }

    #[test]
    fn a_backslash_keeps_the_next_character() {
        assert_eq!(words(r"say a\ b \'c\'"), ["say", "a b", "'c'"]);
        assert_eq!(words(r#"say "a \"b\" \n" 'c\d'"#), ["say", r#"a "b" \n"#, r"c\d"]);
    }

    #[test]
    fn nothing_is_expanded_or_piped() {
        assert_eq!(
            words("db:show $HOME *.rs | cat ; rm -rf / && `id` $(id)"),
            [
                "db:show", "$HOME", "*.rs", "|", "cat", ";", "rm", "-rf", "/", "&&", "`id`", "$(id)"
            ]
        );
    }

    #[test]
    fn an_open_quote_is_refused() {
        assert_eq!(split("say 'open"), Err(SplitError::UnclosedQuote));
        assert_eq!(split(r#"say "open"#), Err(SplitError::UnclosedQuote));
        assert_eq!(split("say open\\"), Err(SplitError::TrailingBackslash));
    }

    #[test]
    fn php_artisan_in_front_is_dropped() {
        assert_eq!(without_artisan("php artisan migrate --force"), "migrate --force");
        assert_eq!(without_artisan("  php artisan   route:list "), "route:list");
        assert_eq!(without_artisan("artisan migrate"), "migrate");
        assert_eq!(without_artisan("./artisan migrate"), "migrate");
        assert_eq!(without_artisan("php artisan"), "");
        assert_eq!(without_artisan("migrate --force"), "migrate --force");
        assert_eq!(without_artisan("php artisanal"), "php artisanal");
        assert_eq!(without_artisan("artisan:thing"), "artisan:thing");
    }

    #[test]
    fn the_name_is_the_first_word() {
        assert_eq!(name_of("php artisan migrate:fresh --seed"), "migrate:fresh");
        assert_eq!(name_of(" route:list"), "route:list");
        assert_eq!(name_of(""), "");
    }

    #[test]
    fn a_command_never_asks_a_question() {
        assert_eq!(
            arguments("php artisan migrate --force").unwrap(),
            ["migrate", "--force", "--no-interaction"]
        );
        assert_eq!(arguments("migrate -n").unwrap(), ["migrate", "-n"]);
        assert_eq!(
            arguments("migrate --no-interaction").unwrap(),
            ["migrate", "--no-interaction"]
        );
    }

    #[test]
    fn commands_that_never_end_or_destroy_are_known() {
        assert!(never_ends("serve") && never_ends("queue:work") && !never_ends("migrate"));
        assert!(destroys("migrate:fresh") && destroys("db:wipe") && !destroys("migrate"));
    }

    #[test]
    fn long_output_is_cut_off() {
        assert_eq!(limit("short"), "short");
        assert_eq!(limit(&"a".repeat(OUTPUT_LIMIT)).len(), OUTPUT_LIMIT);
        assert_eq!(limit(&"é".repeat(OUTPUT_LIMIT + 5)).chars().count(), OUTPUT_LIMIT + 3);
        assert!(limit(&"a".repeat(OUTPUT_LIMIT + 1)).ends_with("a..."));
    }

    #[test]
    fn moments_are_iso_8601() {
        assert_eq!(iso8601(0), "1970-01-01T00:00:00+00:00");
        assert_eq!(iso8601(951_782_400), "2000-02-29T00:00:00+00:00");
        assert_eq!(iso8601(1_796_156_100), "2026-12-01T20:15:00+00:00");
        assert_eq!(iso8601(4_102_444_799), "2099-12-31T23:59:59+00:00");
    }

    #[test]
    fn seconds_have_two_decimals() {
        assert!((seconds(Duration::from_millis(1234)) - 1.23).abs() < f64::EPSILON);
        assert!(seconds(Duration::ZERO).abs() < f64::EPSILON);
    }
}
