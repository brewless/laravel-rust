# Changelog

## 0.3.1 - 2026-12-02

The edge keeps less: three changes to `CacheAtEdge` after a security review (BL-418). Update if
your application tells callers apart by anything other than a cookie or `Authorization`.

### Changed

- A request that says who is asking under a name of the application's own is not anonymous any
  more: a header whose name holds `auth`, `token`, `api-key`, `apikey`, `secret`, `session`,
  `signature`, `tenant` or `xsrf` (`X-Api-Key`, `X-Auth-Token`, `X-XSRF-TOKEN`, …), and
  `X-Requested-With` and `X-Inertia`. Before, only `Cookie` and `Authorization` counted, so the
  answer to `GET /api/me` with `X-Api-Key` was marked public and kept for every visitor.
- A `404` is kept for 60 seconds at most, not for the whole of `BREWLESS_EDGE_CACHE`: an address
  that is not there yet may be there a minute later.
- An answer to a GET or HEAD that is not marked and has no `Cache-Control` of its own gets
  `Cache-Control: no-cache, private`, so no setting of the edge decides whether it is kept. A
  `Cache-Control` the application sets is still never touched. With `BREWLESS_EDGE_CACHE=0`
  nothing is added, as before.

An answer that depends on something the request does not show, such as the visitor's address or
`Accept-Language`, still has to say so itself, with `Cache-Control` or `Vary`.

## 0.3.0 - 2026-12-02

The worker sleeps: a queue at Scaleway Queues calls it when a job arrives (BL-411).

### Added

- Cargo feature `sqs`: every job the `sqs` connection queues is signed with a key derived from
  the application key, by a driver the provider puts in the place of the framework's own under
  the same connection name. A queue trigger at Scaleway posts a job to `/` of the worker without
  any secret; a job whose signature holds, and that was signed within `BREWLESS_JOB_MAX_AGE`
  seconds (3600), runs there with a worker of its own, as `queue:work` runs it. The names
  (`brewless_signature`, `brewless_queue`, `brewless_attempts`, `brewless_signed_at`) and the
  answers (`200` whatever became of the job, `{"ok": false, "dropped": true}` for one that is not
  run, `409` for one another request is handling) are those of the PHP package.
- Each delivery runs once, marked in the application's cache by its signature. A job that is
  tried again goes back on its queue as a new message, one attempt further, signed again.
- `/_ops/status` reports `signed_jobs: true` and always the `schedule` for an application that
  signs, so Brewless calls the scheduler only at the moments of the schedule and lets the queue
  call the worker. The first status call of a container works what a release that did not sign
  left on the queue, for at most ten seconds.
- After a rotation of `APP_KEY`, a job signed with one of `APP_PREVIOUS_KEYS` still runs.
- `BREWLESS_SIGNED_JOBS=false` keeps the framework's own driver.
- Cargo feature `s3`: `files::make_public`, `make_private` and `make_public_on` set who may
  read a file in the application's bucket. The framework's `s3` disk writes every file private,
  and the files address at the edge only serves public ones.

### Changed

- A `POST /` without a secret whose body is a JSON object with a string in `payload` is taken
  as a job on a container that has the ops secret, and answered; before, it went on to the
  application. The body of such a post is read whatever its content type, except a form.
- Without the feature `sqs`, or when nothing can be signed, everything is as it was: `schedule`
  is left out on `sqs` and Brewless looks in every minute.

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
