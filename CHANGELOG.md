# Changelog

## 0.5.3 - 2026-12-26

### Security

- `lettre` is at least 0.11.26 and `serde_json` at least 1.0.157. The versions before have known
  holes, among them line breaks that inject a header or an SMTP command, and a stack overflow while
  parsing JSON from outside. Run `cargo update` in your application to take them (BL-614).

## 0.5.2 - 2026-12-16

### Fixed

- A private web container's pages are kept at the edge again (BL-582). With `edge.private_origin`
  the edge sends Scaleway's token in `X-Auth-Token` on every request, Scaleway passes it on, and
  `cache::identifies` read it as a header that names the caller, so no page was kept. The edge
  now names the header that carries its token in `X-Brewless-Origin-Token`, and `TrustEdge` takes
  both off a request that carries the edge secret (`edge::drop_origin_token`). Without the secret
  only the naming header goes; it can never name `cdn-host`, `host`, `cookie`, an `x-forwarded-*`
  or an `x-brewless-*` header. The token no longer reaches the application or its logs.

## 0.5.1 - 2026-12-11

Runs on `laravel-rust` 0.3.0 (BL-550).

### Changed

- The crate accepts `laravel-rust` from 0.1.2 up to and including 0.3.x. Before, it asked for
  0.1, so an application on `laravel-rust` 0.2 or 0.3 built two copies of the framework and the
  service provider did not fit. Nothing in the crate had to change for 0.3.0: the database
  layer that replaced `sqlx` and the new CSRF answer are the application's concern, and the
  limits under "What it does not do" are still those of 0.1.

## 0.5.0 - 2026-12-07

The edge cache knows `edge.vary_query` and `edge.ignore_query` (BL-530).

### Fixed

- Brewless gives the container `BREWLESS_EDGE_VARY_QUERY` and `BREWLESS_EDGE_IGNORE_QUERY`, and
  `CacheAtEdge` no longer marks public an answer to a request whose query string the edge does not
  keep apart: a parameter `vary_query` does not name, one given twice, or a query string that is
  one parameter of `ignore_query` alone. Before, a page that showed such a parameter (a search
  term, a message) was kept under the address without it and given to every visitor of that
  address. The same rule as `brewless/laravel` 1.16.0.

## 0.4.0 - 2026-12-02

A signed job is bound to its environment (BL-418).

### Changed

- The key jobs are signed with is derived from the application key and the environment
  (`BREWLESS_ENVIRONMENT`, which Brewless gives every container of an environment). A job signed
  on test is refused on production, even with the same `APP_KEY` and a queue of the same name.
  Before, only the queue name told them apart. Off Brewless, without `BREWLESS_ENVIRONMENT`, the
  key is the one 0.3 used. The signing driver and the delivery route read the key from the same
  place (`signature::keys_of`), so both sides always agree.
- `signature::keys` takes the environment as a third argument. `SigningKey::derive_for` derives
  the key of one environment; `SigningKey::derive` is the key without one, as before.

### Fixed

- The output of a command run through `/_ops/command` is kept in memory no further than the
  100,000 characters that are reported (at most about 400 KB), so a command that prints without
  end no longer fills the container's memory (BL-418, P3).

### Upgrading

**A job that 0.3 signed and that is still on the queue when the new release goes live fails
once:** its signature does not hold under the new key, so it is answered with a `200` that says
it was dropped, with a warning in the log, and does not run. Deploy when the queue is empty, or
dispatch such jobs again. The same happens once on the first deploy after Brewless starts giving
`BREWLESS_ENVIRONMENT` to every container, for an environment that did not have it before.

## 0.3.2 - 2026-12-02

The rest of the security review (BL-418): what an ops call may run, what a post to `/` is taken
for, where a signed job runs, and what is trusted on whose word. One new switch,
`BREWLESS_REQUIRE_EDGE`, off unless you turn it on.

### Added

- `BREWLESS_REQUIRE_EDGE=true`: with an edge secret, a request that did not come through the edge
  gets a `421`, so nobody walks around the edge's firewall and limits on the container's own
  address. Still answered without the edge: `GET /up`, a call with the ops secret, a trigger of
  the provider and a signed job on `POST /`, and the test address. Off by default; nothing
  changes until it is set.
- `BREWLESS_QUEUES`: the queues an application puts jobs on next to the one Brewless gave it, for
  the check on `brewless_queue` below.
- `runtime::name` reads the name of a command the way the line is split when it runs.
  `runtime::name_of`, which takes the first word as it was written, is deprecated.

### Changed

- A destructive or never-ending command is refused however it is written: `"migrate:fresh"
  --force`, `'db:wipe'`, `migrate\:fresh` and `--quiet migrate:fresh` ran on `/_ops/command` and
  `/_ops/migrate`, because the check read the first word as it stood while the command line took
  the quotes and the backslash off.
- A post to `/` is taken as a job only by an application that signs its jobs. Before, every
  container with an ops secret answered any JSON object with a `payload` itself and wrote an id
  from that unchecked message in its log. At an application that signs no jobs such a post is
  now the application's own; a dropped job is logged with the reason and nothing the message
  says itself. The answers at an application that signs are what they were, also for a message
  without a signature: a `200` that says it was dropped, so a trigger does not send it again.
- A signed job runs only when the queue it names (`brewless_queue`) is the application's own
  queue (`SQS_QUEUE`) or one of `BREWLESS_QUEUES`: with one `APP_KEY` in two environments, a job
  signed in one was accepted in the other. What is signed did not change, so jobs signed by 0.3.0
  and 0.3.1 still run. An application that has jobs on other queues delivered to its worker names
  those queues in `BREWLESS_QUEUES`.
- When the cache cannot be reached a delivered job does not run and the answer is a `503`, so the
  provider delivers it again. Before, it ran without anything saying whether it ran before.
- With `Cdn-Host` on a request from the edge, `X-Forwarded-Host` is never read. Before, a
  `Cdn-Host` that named no domain of the application let `X-Forwarded-Host` name one.
- The container's address at Scaleway and the names under `BREWLESS_PREVIEW_DOMAINS` are told to
  the framework's host check only on Brewless (an ops secret, an edge secret or `RELEASE`). An
  application that runs somewhere else answers only for the domains it named itself.
- A request with the ops secret on an `/_ops/` route the package does not have reaches the
  application without the `X-Brewless-Ops` header, and with the extension `FromOps` that says the
  secret was checked. The package's own ops answers carry `Cache-Control: no-store`.

### Fixed

- A row of `queue:failed` whose last cell only looks like a moment no longer stops
  `/_ops/status`: a character of more than one byte where the seconds stand was cut in two.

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
