# Changelog

## 0.2.1 - 2026-12-01

Found while the schedule, a queue at Scaleway Queues, mail and files were proven live (BL-411).

### Fixed

- `/_ops/status` no longer asks a queue at Scaleway Queues how many jobs it holds. Scaleway
  refuses the question (`InvalidQueryParameter: The query string is malformed or does not adhere
  to the standards.`), and every status call, one per deploy and one per look at the console,
  wrote that refusal to the application's log as an error. `jobs_waiting` is `0` there, as it was;
  a queue at AWS itself and the `database` and `redis` connections are still counted.

## 0.2.0 - 2026-12-01

The package is complete enough for a real application (BL-411).

### Added

- `brewless_laravel::run(app::configure())` for `src/main.rs`, and `behind_edge(&application)`.
  Behind the edge, generated URLs, redirects, signed URLs and `Request::ip()` now follow the
  visitor: a request whose forwarded headers the framework read before they could be checked
  is sent through the application once more, with only the headers the edge secret allows.
- `POST /_ops/schedule`, `POST /_ops/queue` and `POST /_ops/queue/retry`, and the trigger on
  `POST /` now runs its task: `schedule:run`, and `queue:work --stop-when-empty --max-time=45`.
- `/_ops/status` reports the schedule (`schedule:list --json`), the failed jobs
  (`queue:failed`), the jobs waiting, both heartbeats, and `signed_jobs: false`.
- The `sqs` queue connection gets the key and endpoint of a queue at Scaleway
  (`SQS_ACCESS_KEY_ID`, `SQS_SECRET_ACCESS_KEY`, `SQS_ENDPOINT`, `SQS_REGION`), without touching
  the `AWS_*` variables the files use.
- Mail over SMTP: a mailer named `smtp` that reads `MAIL_HOST`, `MAIL_PORT`, `MAIL_USERNAME`,
  `MAIL_PASSWORD`, `MAIL_SCHEME`, `MAIL_CA_FILE` and `MAIL_TIMEOUT`. Cargo feature `mail`, on by
  default.
- The test address: a name under `BREWLESS_PREVIEW_DOMAINS` (`brewless.dev`) is answered, over
  HTTPS, with `X-Robots-Tag: noindex, nofollow` and a `robots.txt` that disallows everything.
- The edge may name the visitor's hostname in `X-Forwarded-Host` as well as in `Cdn-Host`.
- Scaleway's region `it-mil` in the container addresses the application answers for.

### Changed

- On Brewless the provider tells the framework to read the forwarded headers of the
  container's network (`trust_proxies`). Off Brewless the application's own setting stays.
- Without `run`, a request whose hostname came from an `X-Forwarded-Host` the edge secret does
  not cover is refused with `400 Bad Request`.
- A request without the edge secret now has an address: the one Scaleway's front end saw.
  Before, it had none.
- `BREWLESS_EDGE_CACHE` set to nothing turns the edge cache off, as in the PHP package.
- `trusted_hosts` takes the package's configuration instead of a list of domains.

## 0.1.0 - 2026-12-01

The trial (BL-409): `/_ops/migrate`, `/_ops/command`, `/_ops/status`, the trigger as a task with
nothing to do, trust in the edge for `Request::url()`, and the edge cache.
