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

/// The first word of a command line, as it was written. A quote or a backslash in it is not
/// read, so this is not the name the console runs: [`name`] is.
#[deprecated(
    since = "0.3.2",
    note = "use `name`, which reads quotes and backslashes as `split` does"
)]
#[must_use]
pub fn name_of(command: &str) -> &str {
    without_artisan(command).split_whitespace().next().unwrap_or_default()
}

/// The name of a command as the console reads it: the first of the arguments [`split`] makes of
/// the line that is not an option. Empty when the line names no command.
///
/// # Errors
///
/// Fails when the line does not split into arguments.
pub fn name(command: &str) -> Result<String, SplitError> {
    Ok(split(without_artisan(command))?
        .into_iter()
        .find(|argument| !argument.starts_with('-'))
        .unwrap_or_default())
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
    run_with(command, &[]).await
}

/// Run one console command with variables of its own next to the container's.
///
/// # Errors
///
/// As [`run`].
pub async fn run_with(command: &str, variables: &[(&str, &std::ffi::OsStr)]) -> Result<Ran, Failed> {
    let arguments = arguments(command).map_err(Failed::Split)?;
    let executable = std::env::current_exe().map_err(|error| Failed::Process(laravel::Error::from(error)))?;

    let printed = Arc::new(Mutex::new(Vec::<u8>::new()));
    let sink = Arc::clone(&printed);

    let mut line = vec![executable.into_os_string()];
    line.extend(arguments.into_iter().map(Into::into));

    let result = Process::new(line)
        .envs(
            variables
                .iter()
                .map(|(name, value)| (std::ffi::OsString::from(name), value.to_os_string())),
        )
        .timeout(i64::try_from(OPS_TIME_LIMIT).unwrap_or(900).seconds())
        .quietly()
        .on_output(move |output| {
            keep(&mut sink.lock().unwrap_or_else(PoisonError::into_inner), output.bytes());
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

/// The worker for one call: until the queue is empty or the time is up, the named queues first.
#[must_use]
pub fn queue_work(queues: Option<&[String]>, seconds: u64) -> String {
    let mut command = format!("queue:work --stop-when-empty --max-time={seconds}");

    if let Some(queues) = queues.filter(|queues| !queues.is_empty()) {
        command.push_str(" --queue=");
        command.push_str(&queues.join(","));
    }

    command
}

/// The moments the application's schedule has work, from what `schedule:list --json` printed:
/// each task's cron expression, its time zone, and what it runs. `None` when what was printed is
/// not that list.
///
/// One line of JSON, a list of objects:
///
/// ```json
/// [{"expression":"0 * * * *","command":"app inspire","description":null,
///   "next_due_date":"2026-12-01 22:00:00 +00:00","next_due_date_human":"37 minutes from now",
///   "timezone":"UTC","has_mutex":false,"repeat_seconds":null,"environments":[],"on_one_server":false}]
/// ```
///
/// `description` is the name a task was given (`.name("...")`), `command` what it runs. The
/// framework writes a console command as `app <command>`, whatever the executable is called;
/// the `app ` is dropped. Every schedule is read in UTC.
#[must_use]
pub fn scheduled_moments(printed: &str) -> Option<Vec<serde_json::Value>> {
    let listed: Vec<serde_json::Value> = printed
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with('['))
        .find_map(|line| serde_json::from_str(line).ok())?;

    listed
        .iter()
        .map(|task| {
            let text = |key: &str| {
                task.get(key)
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
            };
            let command = text("command").map(|command| command.strip_prefix("app ").unwrap_or(command));

            Some(serde_json::json!({
                "expression": text("expression")?,
                "timezone": text("timezone").unwrap_or("UTC"),
                "task": text("description").or(command).unwrap_or_default(),
            }))
        })
        .collect()
}

/// A job that failed for good, as `queue:failed` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedJob {
    pub id: String,
    pub name: Option<String>,
    pub queue: String,
    pub failed_at: Option<String>,
}

impl FailedJob {
    /// The keys of the PHP package.
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "name": self.name,
            "queue": self.queue,
            "failed_at": self.failed_at,
        })
    }
}

/// The failed jobs in what `queue:failed` printed: a table with the columns `ID`, `Queue`
/// (`connection:queue`), `Job` and `Failed at`, drawn with or without borders. Lines that are
/// not a row of that table (a border, a message, a warning) are skipped.
#[must_use]
pub fn failed_jobs(printed: &str) -> Vec<FailedJob> {
    let mut jobs = Vec::new();
    let mut in_table = false;

    for line in printed.lines() {
        let cells = cells(line);

        if !in_table {
            in_table = cells.first().is_some_and(|cell| cell.eq_ignore_ascii_case("id"))
                && cells.get(1).is_some_and(|cell| cell.eq_ignore_ascii_case("queue"));
            continue;
        }

        let [id, queue, rest @ ..] = cells.as_slice() else {
            continue;
        };
        if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-') {
            continue;
        }

        let (name, failed_at) = match rest {
            [name, failed_at, ..] => (Some(name), Some(failed_at)),
            // A job without a name leaves its cell empty, and the columns close up.
            [only] if is_moment(only) => (None, Some(only)),
            [only] => (Some(only), None),
            [] => (None, None),
        };

        jobs.push(FailedJob {
            id: id.clone(),
            name: name.filter(|name| !name.is_empty()).cloned(),
            // `connection:queue`; the PHP package names the queue alone.
            queue: queue
                .split_once(':')
                .map_or(queue.as_str(), |(_, queue)| queue)
                .to_owned(),
            failed_at: failed_at.and_then(|moment| moment_as_iso8601(moment)),
        });
    }

    jobs
}

/// The cells of one line of a table: split on the borders when it has them, else on two spaces
/// or more.
fn cells(line: &str) -> Vec<String> {
    let line = line.trim();
    let bordered = line.contains('|') || line.contains('\u{2502}') || line.contains('\u{2506}');

    let cells: Vec<String> = if bordered {
        line.split(['|', '\u{2502}', '\u{2506}', '\u{2551}'])
            .map(|cell| cell.trim().to_owned())
            .collect()
    } else {
        let mut cells = Vec::new();
        let mut rest = line;
        while let Some(end) = rest.find("  ") {
            cells.push(rest[..end].trim().to_owned());
            rest = rest[end..].trim_start();
        }
        cells.push(rest.trim().to_owned());
        cells
    };

    // The borders at both ends leave an empty cell there.
    let cells: Vec<String> = if bordered {
        let last = cells.len().saturating_sub(1);
        cells
            .into_iter()
            .enumerate()
            .filter(|(index, cell)| !((*index == 0 || *index == last) && cell.is_empty()))
            .map(|(_, cell)| cell)
            .collect()
    } else {
        cells
    };

    cells
}

/// `2026-12-01 20:15:00`, with or without a `T` and a zone behind it.
fn is_moment(text: &str) -> bool {
    let bytes = text.as_bytes();

    bytes.len() >= 19
        && bytes[..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && (bytes[10] == b' ' || bytes[10] == b'T')
        && bytes[13] == b':'
        && bytes[16] == b':'
}

/// A moment the console printed, as ISO 8601. The framework's clock is in UTC and its console
/// prints the time of day without naming a zone, so a moment without one is in UTC.
fn moment_as_iso8601(moment: &str) -> Option<String> {
    if !is_moment(moment) {
        return None;
    }

    // `is_moment` looks at the marks between the digits, not at what stands where digits should:
    // a cell with other characters in those places may not be cut there at all.
    let (date, time, zone) = (moment.get(..10)?, moment.get(11..19)?, moment.get(19..)?);

    Some(match zone.trim() {
        "" | "UTC" | "Z" => format!("{date}T{time}+00:00"),
        zone => format!("{date}T{time}{zone}"),
    })
}

/// The most a command's output is kept in memory: enough for [`limit`] to cut it at
/// [`OUTPUT_LIMIT`] characters of up to four bytes each, and to know there was more.
const KEPT_BYTES: usize = (OUTPUT_LIMIT + 1) * 4;

/// Add what a command printed to what is kept of it, no further than [`KEPT_BYTES`]: a command
/// that prints without end does not fill the container's memory.
fn keep(printed: &mut Vec<u8>, bytes: &[u8]) {
    let room = KEPT_BYTES.saturating_sub(printed.len());

    printed.extend_from_slice(&bytes[..bytes.len().min(room)]);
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
    fn the_name_is_the_first_argument_that_is_not_an_option() {
        assert_eq!(name("php artisan migrate:fresh --seed").unwrap(), "migrate:fresh");
        assert_eq!(name(" route:list").unwrap(), "route:list");
        assert_eq!(name("--quiet -n migrate:fresh --force").unwrap(), "migrate:fresh");
        assert_eq!(name("").unwrap(), "");
        assert_eq!(name("php artisan --quiet").unwrap(), "");
    }

    #[test]
    fn the_name_is_read_the_way_the_command_is_split() {
        for written in [
            r#""migrate:fresh" --force"#,
            "'migrate:fresh'",
            r"migrate\:fresh",
            r"mig'rate:fr'esh --seed",
            r#"php artisan -n "migrate:fresh""#,
        ] {
            let name = name(written).unwrap();

            assert_eq!(name, "migrate:fresh", "{written}");
            assert!(destroys(&name), "{written}");
        }

        assert!(never_ends(&name(r"'queue:work' --tries=3").unwrap()));
        assert_eq!(name("'migrate:fresh"), Err(SplitError::UnclosedQuote));
    }

    #[test]
    fn a_cell_that_only_looks_like_a_moment_is_none() {
        // Three bytes where the seconds stand: cutting after the second one would split a character.
        assert_eq!(moment_as_iso8601("2026-12-01 20:15:\u{20ac}"), None);
        assert_eq!(moment_as_iso8601("2026-12-01 20:15:\u{20ac}0 UTC"), None);
        assert_eq!(
            moment_as_iso8601("2026-12-01 20:15:00 \u{20ac}").as_deref(),
            Some("2026-12-01T20:15:00\u{20ac}")
        );

        let printed = "ID  Queue  Job  Failed at\n1  database:default  Send  2026-12-01 20:15:\u{20ac}\n";
        assert_eq!(failed_jobs(printed)[0].failed_at, None);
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
    fn output_is_kept_no_further_than_the_limit_needs() {
        let mut printed = Vec::new();
        for _ in 0..10 {
            keep(&mut printed, "é".repeat(OUTPUT_LIMIT).as_bytes());
        }

        assert_eq!(printed.len(), KEPT_BYTES);
        let output = limit(&String::from_utf8_lossy(&printed));
        assert_eq!(output.chars().count(), OUTPUT_LIMIT + 3);
        assert!(output.ends_with("é..."));
    }

    #[test]
    fn long_output_is_cut_off() {
        assert_eq!(limit("short"), "short");
        assert_eq!(limit(&"a".repeat(OUTPUT_LIMIT)).len(), OUTPUT_LIMIT);
        assert_eq!(limit(&"é".repeat(OUTPUT_LIMIT + 5)).chars().count(), OUTPUT_LIMIT + 3);
        assert!(limit(&"a".repeat(OUTPUT_LIMIT + 1)).ends_with("a..."));
    }

    #[test]
    fn the_schedule_is_read_from_what_the_console_prints() {
        let printed = concat!(
            "   WARN  Cache store `memory` keeps its locks in one process.\n",
            r#"[{"expression":"0 * * * *","command":"app inspire","description":null,"timezone":"UTC"},"#,
            r#"{"expression":"*/5 * * * *","command":"app reports:send '--weekly'","description":"Weekly report","timezone":"UTC"},"#,
            r#"{"expression":"30 7 * * 1-5","command":"/usr/bin/backup","description":null}]"#,
            "\n"
        );

        assert_eq!(
            scheduled_moments(printed).unwrap(),
            [
                serde_json::json!({ "expression": "0 * * * *", "timezone": "UTC", "task": "inspire" }),
                serde_json::json!({ "expression": "*/5 * * * *", "timezone": "UTC", "task": "Weekly report" }),
                serde_json::json!({ "expression": "30 7 * * 1-5", "timezone": "UTC", "task": "/usr/bin/backup" }),
            ]
        );
        assert_eq!(scheduled_moments("[]\n").unwrap(), Vec::<serde_json::Value>::new());
    }

    #[test]
    fn what_is_not_the_schedule_is_no_schedule() {
        assert_eq!(scheduled_moments(""), None);
        assert_eq!(
            scheduled_moments("scheduled task `x` has no occurrence within four years\n"),
            None
        );
        assert_eq!(scheduled_moments(r#"[{"command":"app inspire"}]"#), None);
        assert_eq!(scheduled_moments("[1, 2]"), None);
    }

    #[test]
    fn failed_jobs_are_read_from_the_consoles_table() {
        let printed = concat!(
            "ID                                    Queue             Job                             Failed at\n",
            "01a2337c-a30c-7364-9a05-5d9884ab548e  database:default  http::handlers::proof::Explode  2026-12-01 21:22:16\n",
            "01a2337c-0000-7364-9a05-5d9884ab548e  sqs:mail                                          2026-12-01 20:15:00\n",
        );

        assert_eq!(
            failed_jobs(printed),
            [
                FailedJob {
                    id: "01a2337c-a30c-7364-9a05-5d9884ab548e".to_owned(),
                    name: Some("http::handlers::proof::Explode".to_owned()),
                    queue: "default".to_owned(),
                    failed_at: Some("2026-12-01T21:22:16+00:00".to_owned()),
                },
                FailedJob {
                    id: "01a2337c-0000-7364-9a05-5d9884ab548e".to_owned(),
                    name: None,
                    queue: "mail".to_owned(),
                    failed_at: Some("2026-12-01T20:15:00+00:00".to_owned()),
                },
            ]
        );
    }

    #[test]
    fn a_message_instead_of_a_table_is_no_failed_job() {
        assert!(failed_jobs("No failed jobs found.\n").is_empty());
        assert!(failed_jobs("Failed jobs aren't kept. `config.queue.failed` is `FailedJobs::Discard`.\n").is_empty());
        assert!(failed_jobs("").is_empty());
        assert!(failed_jobs("error: connection refused\nID  nothing\n").is_empty());
    }

    #[test]
    fn the_worker_runs_until_the_queue_is_empty_or_the_time_is_up() {
        assert_eq!(queue_work(None, 45), "queue:work --stop-when-empty --max-time=45");
        assert_eq!(
            queue_work(Some(&["high".to_owned(), "default".to_owned()]), 45),
            "queue:work --stop-when-empty --max-time=45 --queue=high,default"
        );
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
