# brewless-laravel

Runs a [Laravel for Rust](https://laravel.com/rust) application on
[Brewless](https://brewless.eu): serverless containers at Scaleway behind the bunny.net edge.
It is the Rust counterpart of the PHP package `brewless/laravel`. It answers the routes
Brewless calls (release, command, schedule, queue, status), believes the edge in front of the
application and nobody else, lets the edge keep public pages, and sends mail over SMTP.

Built and tested against `laravel-rust` 0.1.2, 0.1.3 and 0.3.0. Rust 1.99 or newer.

## Installing it

```toml
[dependencies]
brewless-laravel = { version = "0.5.1", features = ["sqs"] }   # "sqs": see "Signed jobs"
```

Two lines in the application. In `src/app.rs`, the provider:

```rust
Application::configure()
    .with_providers(|providers| {
        providers.add(brewless_laravel::BrewlessServiceProvider);
    })
```

In `src/main.rs`, start the application through the package:

```rust
fn main() -> ExitCode {
    brewless_laravel::run(app::configure())   // was: app::configure().run()
}
```

`run` is the framework's own `run()`: the server, every console command, its shutdown and its
ticks are untouched. The one thing it adds is described under "Trust in the edge". Without it
everything else in this README still works, and so do generated URLs once the edge sends
`X-Forwarded-Host`; only `Request::ip()` is then an edge server instead of the visitor.

In a test, or when you serve the application yourself, call `brewless_laravel::behind_edge(&app)`
on the application you created.

## What it does

The provider adds its global middleware in front of the framework's own, in this order:
`TrustEdge`, `PreviewHost`, `OpsRoutes`, `RequireEdge` (only with `BREWLESS_REQUIRE_EDGE=true`),
`CacheAtEdge`. It tells the framework's host check which
hosts the application answers for, hands the `sqs` queue connection the key of a queue at
Scaleway, and adds the `smtp` mailer.

### Ops routes (`OpsRoutes`)

Answered only with the ops secret, in the header `X-Brewless-Ops` or in the JSON body as `secret`,
compared in constant time. Without the secret, or on a container started without one, the request
is passed on untouched: it gets the application's own 404, exactly like any address that does not
exist. Every answer is JSON with `ok`, in the shapes of the PHP package, and carries
`Cache-Control: no-store`.

A request with the secret on a route under `/_ops/` the package does not have is passed on to the
application, for a route of its own there. It arrives without the `X-Brewless-Ops` header and
with the extension `FromOps`: `request.extension::<FromOps>()` says the ops secret was checked,
and the application never holds the secret itself.

| Route | Body | Answer |
| --- | --- | --- |
| `POST /_ops/migrate` | `{"commands": ["migrate --force", ...]}` | `{"ok": true, "commands": {"<command>": "<output>"}, "seconds": 0.12}` |
| `POST /_ops/migrate` | no `commands` | runs `migrate --force`: `{"ok": true, "migrate": "<output>", "seconds": 0.12}` |
| `POST /_ops/command` | `{"command": "route:list"}` | `{"ok": true, "exit_code": 0, "output": "...", "seconds": 0.04, "refused": false}` |
| `POST /_ops/schedule` | | runs `schedule:run`: `{"ok": true, "output": "...", "seconds": 0.21}` |
| `POST /_ops/queue` | optional `{"queues": ["high", "default"]}` | works the queue: `{"ok": true, "output": "...", "seconds": 1.4}` |
| `POST /_ops/queue/retry` | | puts every failed job back: `{"ok": true, "retried": 2}` |
| `GET /_ops/status` | | see below |
| `POST /` | `{"secret": "...", "task": "tick"}` | `{"ok": true, "schedule": {"output", "seconds"}, "queue": {"output", "seconds"}}` |
| `POST /` | `{"secret": "...", "task": "schedule"}` or `"queue"` (with optional `queues`) | `{"ok": true, "output": "...", "seconds": 0.2}` |

A task that cannot be started answers `500` with `{"ok": false}`; the reason goes to the
application's log, not into the answer. `queues` that is not a list of one to twenty names, and a
`task` that is not one of the three, answer `422`.

**How a command runs.** As the application's own executable (`std::env::current_exe()`) with the
command's arguments, in the application's directory, without a shell and with `--no-interaction`.
A leading `php artisan` is dropped, because Brewless sends commands the way a Laravel PHP project
writes them. Standard output and standard error come back as one text, cut off at 100,000
characters. A command may take 15 minutes.

**Release.** Stops at the first command that does not end with exit code 0, and answers `500`
with `{"ok": false, "error": "Release command \"...\" ended with exit code 1."}`. Commands that
never end (`serve`, `queue:work`, ...) or throw data away (`migrate:fresh`, `db:wipe`, ...) are
refused, here and on `/_ops/command`. The name is read the way the line is split when it runs:
the first argument that is not an option, with quotes and backslashes taken off. So
`"migrate:fresh" --force`, `'db:wipe'`, `migrate\:fresh` and `--quiet migrate:fresh` are refused
like `migrate:fresh`.

**Schedule.** One call is one `schedule:run`, as cron does every minute on a server. The
framework reads every schedule in UTC.

**Queue.** One call is `queue:work --stop-when-empty --max-time=45` (and `--queue=a,b` when the
call names queues): until the queue is empty or 45 seconds are over, so a call fits inside the
minute between two triggers. On the `database` connection the worker is not started when
nothing is due. How often a job is tried is the job's own (`#[job(tries = 3)]`); the framework's
worker has no `--tries`.

**Status.** `GET /_ops/status`:

```json
{
  "ok": true,
  "release": "174",
  "schedule_heartbeat": "2026-12-01T21:17:33+00:00",
  "queue_heartbeat": "2026-12-01T21:17:33+00:00",
  "jobs_waiting": 0,
  "jobs_failed": 1,
  "failed": [{"id": "01a2337c-a30c-7364-9a05-5d9884ab548e", "name": "app::jobs::Explode", "queue": "default", "failed_at": "2026-12-01T21:04:11+00:00"}],
  "schedule": [{"expression": "0 * * * *", "timezone": "UTC", "task": "inspire"}],
  "signed_jobs": true,
  "edge_secrets": 1,
  "now": "2026-12-01T21:17:40+00:00",
  "package": "brewless-laravel",
  "package_version": "0.5.1",
  "framework": "laravel-rust",
  "framework_version": "0.3.0"
}
```

- `schedule` comes from `schedule:list --json`: the task's name when it has one, else what it
  runs (the framework writes a console command as `app <command>`; the `app ` is dropped).
  `failed` (the first twenty) and `jobs_failed` come from the table `queue:failed` prints,
  `jobs_waiting` from the framework's own count of the default queue (waiting, delayed and
  being worked; 0 when the connection cannot say). A queue at Scaleway Queues refuses to be
  counted, so it is not asked and `jobs_waiting` is 0 there.
- The heartbeats are when `schedule:run` last ran and when the queue was last looked at, on
  this container: a small file in `storage/framework`, never the database.
- `signed_jobs` says whether the application signs the jobs it queues: see "Signed jobs".
  `schedule` is what Brewless reads to call the scheduler only at the moments it has work. An
  application whose jobs wait on a queue at the provider without being signed (no `sqs` feature
  of this package, no application key, a FIFO queue, or `BREWLESS_SIGNED_JOBS=false`) leaves
  `schedule` out and gives the same list as `tasks`: Brewless then keeps looking in every
  minute, because a job its queue delivered would not be taken as a job.
- When `schedule:list --json` fails (a task with no occurrence within four years stops it),
  `schedule` is left out as well.

The routes are answered by middleware, before the framework checks the host, so they work on the
container's own address. They need no session, cookie or CSRF token and are not bound to the 30
seconds a route gets.

### Trust in the edge (`TrustEdge`)

The edge sends the visitor's hostname in `Cdn-Host` (or `X-Forwarded-Host`) and the edge secret
in `X-Brewless-Edge`. When `Cdn-Host` is there it is the only name read: one that is not the
application's leaves the request on the hostname it arrived on, whatever `X-Forwarded-Host` says. With `BREWLESS_EDGE_SECRET` or `BREWLESS_EDGE_SECRET_PREVIOUS`, and only
then, the request is taken as HTTPS on that hostname, when the hostname is one of
`BREWLESS_DOMAINS` or a subdomain of one, and the visitor is the address `BREWLESS_EDGE_HOPS`
entries from the end of `X-Forwarded-For`, once the container network's own entries are taken off.

Without the secret nothing a proxy says about the hostname is believed. The request keeps the
hostname it arrived on; on the container's own address
(`<name>.functions.fnc.<region>.scw.cloud`) and on the test address it is HTTPS; and the visitor
is the last address in `X-Forwarded-For` outside the container's network, which is the one
Scaleway's front end saw and appended itself, never one written in front of it.

**Why `run` is needed.** At Scaleway every request reaches the container from a proxy on
`127.0.0.1`, whoever sent it. The framework decides which forwarded headers to believe by the
address of the proxy, in its kernel, before any middleware runs, and fixes the origin of
generated URLs and the address of `Request::ip()` there. So the provider tells the framework to
read the forwarded headers of the container's network (it has to, or every URL names the
container over `http`), and `TrustEdge` then compares what the kernel believed with what the
secret allows:

1. The same: the request goes on.
2. Different, and the application was started with `brewless_laravel::run`: the request gets
   the forwarded headers the secret allows and nothing else, and is sent through the
   application once more. The kernel then reads only what was checked. Generated URLs,
   redirects, signed URLs and `Request::ip()` are all right. This costs a second pass through
   the kernel (a span, a context), not a second run of your routes.
3. Different, without `run`: a request whose hostname came from an `X-Forwarded-Host` the
   secret does not cover is refused with `400 Bad Request`, so a password mail can never carry
   a link to somebody else's domain. A request through the edge is served; its generated URLs
   are right when the edge sends `X-Forwarded-Host`, and name the container's address when it
   only sends `Cdn-Host`. `Request::ip()` is the last proxy outside the container's network
   (an edge server); the visitor is in `request.extension::<VisitorAddress>()`.

The framework's host check is told to answer for every domain in `BREWLESS_DOMAINS`, the host of
`APP_URL`, their subdomains, the container's address in `fr-par`, `nl-ams`, `pl-waw` and
`it-mil`, and the names under `BREWLESS_PREVIEW_DOMAINS`.

Off Brewless (no ops secret, no edge secret, no `RELEASE`) the provider leaves the
application's trusted proxies alone, and the host check answers only for `BREWLESS_DOMAINS`, the
host of `APP_URL` and their subdomains: not for a container's address or a test address.

**Only through the edge (`RequireEdge`).** The container's own address answers whoever knows it,
without the edge's firewall and limits in front. With `BREWLESS_REQUIRE_EDGE=true` and an edge
secret, a request that did not carry the edge secret gets `421 Misdirected Request`, unless it is
one of the calls that never come through the edge:

- `GET /up`, the health check;
- a call with the ops secret, on `/_ops/*` or as a trigger on `POST /`;
- a signed job a queue delivers on `POST /`;
- a request on the test address (a name under `BREWLESS_PREVIEW_DOMAINS`), which has no edge.

Off by default: turn it on once every visitor reaches the application through the edge, and the
health check of the container is on `/up`. Without an edge secret the variable does nothing.

A request that came through the edge carries the extension `FromEdge`; one on the test address
`OnPreview`.

### The test address (`PreviewHost`)

Brewless gives every environment `<organisation>-<application>-<environment>.brewless.dev`,
pointing straight at the web container: no edge, no secret. A request on a name under
`BREWLESS_PREVIEW_DOMAINS` is answered, over HTTPS, and every answer on it carries
`X-Robots-Tag: noindex, nofollow`; `GET /robots.txt` there answers `Disallow: /`, whatever the
application serves itself. Generated URLs keep the test address, so a page loads its assets
from where it came from.

### Edge cache (`CacheAtEdge`)

A GET or HEAD that does not say who is asking, answered with 200, 301, 308, 404 or 410, without
`Set-Cookie`, without a `Cache-Control` of its own and varying on nothing (but
`Accept-Encoding`), gets `Cache-Control: public, max-age=0, s-maxage=<seconds>`. A 404 for 60
seconds at most. Never on `/_ops/*`.

A request says who is asking with `Cookie`, with `Authorization`, or with a header whose name
holds `auth`, `token`, `api-key`, `apikey`, `secret`, `session`, `signature`, `tenant` or `xsrf`,
such as `X-Api-Key`; `X-Requested-With` and `X-Inertia` count too. Any other answer to a GET or
HEAD that has no `Cache-Control` of its own gets `Cache-Control: no-cache, private`.

> An answer that depends on something else, such as the visitor's address or `Accept-Language`,
> looks the same for everybody to this middleware. Give it a `Cache-Control` or a `Vary` of its
> own, and it is left alone.

A page in the `web` group starts a session and sets its cookie, and Inertia's middleware adds
`Vary: X-Inertia`; neither is kept. A public page opts out:

```rust
route
    .get("/hello", hello::show)
    .without_middleware::<StartSession>()
    .without_middleware::<PreventRequestForgery>()
    .without_middleware::<HandleInertiaRequests>();
```

### A queue at Scaleway Queues

Scaleway's queues speak SQS but take a key of their own, not the key of the application's files.
The framework's `sqs` connection reads `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY`, the same
names as its `s3` disk. Brewless hands the queue's key over as `SQS_ACCESS_KEY_ID` and
`SQS_SECRET_ACCESS_KEY` and the endpoint as `SQS_ENDPOINT`, and the provider gives them to the
`sqs` connection alone. The `AWS_*` variables keep meaning the files. `SQS_PREFIX`, `SQS_QUEUE`
and `AWS_DEFAULT_REGION` are read by the framework itself.

The application needs the framework's `sqs` feature:
`laravel-rust = { version = "0.1", features = ["sqs"] }`. Failed jobs are kept in the
`failed_jobs` table, so a queue at Scaleway still needs the database.

### Signed jobs (feature `sqs`)

Nothing stays running on a serverless container, so something has to call the worker. Without
this feature Brewless calls it every minute, 1,440 times a day, and neither the worker nor a
serverless database ever sleeps. With it the queue itself calls the worker the moment a job is
put on it, crons call the scheduler only at the moments of the schedule, and nothing else wakes
the worker.

```toml
brewless-laravel = { version = "0.5.1", features = ["sqs"] }
```

The provider then puts a driver of its own (`brewless-sqs`) in the place of the framework's,
under the same connection name `sqs`: the application changes nothing. It is the contract of the
PHP package, in the same names.

**What goes on the queue.** One JSON object per job:

```json
{
  "payload": "<the job as the framework wrote it, one string>",
  "brewless_queue": "default",
  "brewless_attempts": 0,
  "brewless_signed_at": 1764630000,
  "brewless_signature": "<HMAC-SHA256, 64 hex characters>"
}
```

The signature is made with a key derived from the application key (`APP_KEY`), which every
container of the application has, and the environment (`BREWLESS_ENVIRONMENT`, which Brewless
gives every container of an environment); the ops secret is not used, because the container that
serves visitors queues jobs too and does not have it. It covers the job, its queue, its attempts
and the moment it was signed. After a rotation a job signed with one of `APP_PREVIOUS_KEYS` still
runs. Without `BREWLESS_ENVIRONMENT`, off Brewless, the key comes from the application key alone.

**What the queue delivers.** A queue trigger at Scaleway posts the message as it stands to `/`
of the worker container, without any secret. A JSON object with the job as a string in `payload`
is taken as a job, on a container that has the ops secret, of an application that signs its
jobs; without a `brewless_signature` that holds it is answered and not run. Any other post to
`/`, and every post at an application that signs no jobs, is the application's own, as it came:
the package neither answers nor logs it.

| The message | Answer |
| --- | --- |
| Signature holds, signed within `BREWLESS_JOB_MAX_AGE` seconds (3600) and not more than a minute ahead | The job runs: `200 {"ok": true, "job": "<name>", "state": "done", "seconds": 0.4}`; `state` is `done`, `failed`, `released` or `delayed` |
| A signature that does not hold, or signed too long ago | `200 {"ok": false, "dropped": true}`, and a warning in the log that says why and nothing the message says itself |
| Signed for a queue that is not this application's | `200 {"ok": false, "dropped": true}`, with the same warning |
| Delivered before and handled | `200 {"ok": false, "dropped": true}` |
| Delivered before and still being handled by another request | `409 {"ok": false}`: the provider tries again later |
| The cache cannot be reached | `503 {"ok": false}`: the job does not run and the provider tries again later |
| The worker for it could not be started | `200 {"ok": false}`, and the reason in the log |

The answer is a success whatever became of the job: refused, the provider would deliver it again
and again. A job that failed for good is kept with the failed jobs, once, and is not delivered
again.

**How the job runs.** With a worker of its own (`queue:work --stop-when-empty --queue=<queue>`,
the application's own executable) that is handed that one message and nothing else, so the
job's tries, backoff and `failed` hook and the failed jobs all apply as they do for
`queue:work`. The provider takes the message off the queue once the request answers. A job that
is tried again therefore goes back on its queue as a new message, one attempt further, signed
again. A delay of more than 15 minutes, the most a queue at the provider takes, is written in the
message, and a job that arrives early is put back for what is left.

**A job runs where it was queued.** The signing key holds the environment, so a job signed in one
environment does not hold in another, even when both have the same `APP_KEY` and name their queue
alike. On top of that, a delivered job runs only when the queue it names (`brewless_queue`) is this
application's: the queue of the connection
(`SQS_QUEUE`, which Brewless names differently for every environment) or one of
`BREWLESS_QUEUES`. An application that puts jobs on other queues than the one Brewless gave it
(`.on_queue("mail")`) and has them delivered names those in `BREWLESS_QUEUES=mail,reports`.

**Each delivery runs once.** A delivery is marked in the application's cache by its signature
before it runs and when it is done, for as long as the signature is good. The provider
delivering a message twice, or someone posting a message they saw, is dropped. The cache has to
be one every container shares (`database`, `redis`). When it cannot be reached nothing says
whether a delivery ran before, so it does not run: the answer is `503` and the provider delivers
it again, until the cache is back.

**A job may take as long as one request to the worker.** Give the worker a `timeout` in
`brewless.yml` above the longest job.

**Reading the queue itself.** `queue:work`, `POST /_ops/queue` and the `queue` and `tick` tasks
still read the queue with the queue's own key. What is read there needs no signature: only who
holds that key can put a message on the queue.

**Upgrading from a release that did not sign.** Jobs such a release left on the queue carry no
signature, so the package does not take them when the queue delivers them: they reach the
application's own `POST /`, and unless that answers with a success the provider keeps them on
the queue. Brewless asks `/_ops/status` right
before it lets the queue call the worker; the first time a container that signs is asked, it
works what waits on the queue itself, for at most ten seconds. A queue with more work than that
at the moment of the first deploy: call `POST /_ops/queue` until it is empty. The PHP package
drops them all.

**Not signed:** an application without `APP_KEY`, a FIFO queue (the framework's driver groups
its messages; this one does not), a job the framework kept in its cache because it was too large
for a message (`overflow`), and `BREWLESS_SIGNED_JOBS=false`. Then the framework's own driver
stays and Brewless looks in every minute.

### A file everybody may read (feature `s3`)

Brewless puts a files address at the edge in front of the application's bucket and gives it as
`AWS_URL`, so `Disk::url()` names it. The edge asks the bucket without a key: only a public file
is served there, every other answers `403`. The framework's `s3` disk sends no ACL, so every file
it writes is private (Laravel for PHP has `Storage::put($path, $contents, 'public')`). Until the
framework has such an option:

```rust
let disk = laravel::storage::default_disk()?;
disk.put("avatars/1.png", bytes).await?;
brewless_laravel::files::make_public("avatars/1.png").await?;   // PutObjectAcl: public-read
let url = disk.url("avatars/1.png").await?;                      // https://cdn.example.eu/avatars/1.png
```

`make_private` takes it back, `make_public_on(disk, path)` names another disk. The edge keeps a
public file for a day unless the bucket says otherwise: give a file that changes a new name.
`temporary_url` goes to the bucket itself and works for private files.

### Mail over SMTP (feature `mail`)

The framework sends mail through Resend, SES or its log. The provider adds a mailer named `smtp`
that reads the variables a Laravel PHP application reads, so what Brewless sets for Scaleway
Transactional Email works unchanged:

```
MAIL_MAILER=smtp
MAIL_HOST=smtp.tem.scaleway.com
MAIL_PORT=587
MAIL_USERNAME=<project id>
MAIL_PASSWORD=<secret key>
```

The connection is STARTTLS, or TLS from the first byte on port 465 (or with `MAIL_SCHEME=smtps`).
A sign-in is never sent over a connection that is not encrypted. A mailer without a sign-in (a
mail catcher on your machine) takes STARTTLS when the server offers it and speaks plainly
otherwise. Blind copies are in the envelope, not in the message. The server's own name for the
message (`queued as <id>`) becomes the sent message's id. The mailer is added only when
`MAIL_HOST` is set and the application has no mailer named `smtp` itself.

## Environment

| Variable | Meaning |
| --- | --- |
| `BREWLESS_OPS_SECRET` | The ops secret. Not set: no ops routes. |
| `BREWLESS_EDGE_SECRET` | The edge secret in force. |
| `BREWLESS_EDGE_SECRET_PREVIOUS` | The one before it, while Brewless replaces it. |
| `BREWLESS_DOMAINS` | The application's domains, comma separated. Not set: the host of `APP_URL`. |
| `BREWLESS_EDGE_HOPS` | Entries the edge writes in `X-Forwarded-For` (2). |
| `BREWLESS_EDGE_CACHE` | Seconds for `s-maxage` (3600). `0`, or set to nothing, turns it off. Read as PHP reads `(int)`. |
| `BREWLESS_PREVIEW_DOMAINS` | The test domains, comma separated (`brewless.dev`). |
| `BREWLESS_REQUIRE_EDGE` | `true` (or `1`, `on`, `yes`): with an edge secret, visitors are answered only through the edge; anything else gets a `421`. Off unless set. |
| `RELEASE` | The release number, reported by `/_ops/status`. |
| `APP_URL` | Read through the framework's own configuration. |
| `SQS_ACCESS_KEY_ID`, `SQS_SECRET_ACCESS_KEY` | The key of the queue, for the `sqs` connection only. Both, or neither. |
| `SQS_ENDPOINT` | The endpoint of the queue (`https://sqs.mnq.fr-par.scaleway.com`). |
| `SQS_REGION` | The region of the queue, when it is not `AWS_DEFAULT_REGION`. |
| `BREWLESS_SIGNED_JOBS` | `false` keeps the framework's own `sqs` driver: nothing is signed. |
| `BREWLESS_JOB_MAX_AGE` | Seconds a signed job is good for (3600). |
| `BREWLESS_QUEUES` | Queues the application puts jobs on next to `SQS_QUEUE`, comma separated. A signed job that names any other queue is not run. |
| `APP_KEY`, `APP_PREVIOUS_KEYS` | What jobs are signed with, through a key derived from them. |
| `BREWLESS_ENVIRONMENT` | The environment, set by Brewless on every container. Mixed into the key jobs are signed with. |
| `MAIL_HOST`, `MAIL_PORT` (587) | The mail server. Without `MAIL_HOST` there is no `smtp` mailer. |
| `MAIL_USERNAME`, `MAIL_PASSWORD` | The sign-in. Both, or neither. |
| `MAIL_SCHEME` (or `MAIL_ENCRYPTION`) | `smtps`/`ssl`: TLS from the first byte. `tls`/`starttls`: STARTTLS. `plain`/`none`: no encryption, only without a sign-in. |
| `MAIL_CA_FILE` | A PEM file with the certificate authority of a mail server of your own. |
| `MAIL_TIMEOUT` | Seconds one step of the SMTP conversation may take (30). |

`BREWLESS_EDGE_CACHE` set to nothing: the framework reads a variable set to nothing as one that
is not set, so for this one the package asks the process's own environment.

Read by the framework itself and set by Brewless: `QUEUE_CONNECTION`, `SQS_PREFIX`, `SQS_QUEUE`,
`AWS_DEFAULT_REGION`, `MAIL_MAILER`, `MAIL_FROM_ADDRESS`, `MAIL_FROM_NAME`, `DATABASE_URL`,
`CACHE_STORE`, `SESSION_DRIVER`.

## Cargo features

| Feature | Default | What it adds |
| --- | --- | --- |
| `mail` | on | The `smtp` mailer (`lettre` with rustls, the `ring` provider the framework installs, and the webpki roots). |
| `sqs` | off | Signed jobs on a queue at Scaleway Queues (`aws-sdk-sqs`, which the framework's own `sqs` feature already brings). |
| `s3` | off | `files::make_public` (`aws-sdk-s3`, which the framework's own `s3` feature already brings). |

Without mail: `brewless-laravel = { version = "0.5.1", default-features = false }`.

## How it differs from brewless/laravel

| | brewless/laravel (PHP) | brewless-laravel (Rust) |
| --- | --- | --- |
| A command | Runs inside the request (`Artisan::call`). | Starts the application's own executable; a command that is not defined ends with the console's own error and exit code. |
| Schedule time zone | `Europe/Amsterdam` unless `SCHEDULE_TIMEZONE` says otherwise. | Always `UTC`: the framework's scheduler has no time zone. `SCHEDULE_TIMEZONE` is not read. |
| Queue tries | `--tries=3` on every call. | The job's own `tries`; the worker has no such option. |
| Signed jobs (a queue trigger that delivers one job per call) | Always, on `sqs` and `database`. The job runs inside the request. The key comes from `APP_KEY` alone. | With the feature `sqs`, on `sqs`. The job runs with a worker of its own, started for that one message. The job is one string inside the message, so the signature does not depend on how the JSON is written. The key comes from `APP_KEY` and `BREWLESS_ENVIRONMENT`. |
| Jobs a release that did not sign left on the queue | Dropped. | Worked from the queue itself at the first status call, for ten seconds; what the queue delivers after that is the application's own post, not a job. |
| A public file | `Storage::put($path, $contents, 'public')`. | `files::make_public($path)` after the write (feature `s3`). |
| `failed[].failed_at`, heartbeats | The application's time zone. | UTC. |
| Heartbeat store | A cache store (`BREWLESS_HEARTBEAT_STORE`, `file`). | A file in `storage/framework`; the variable is not read. |
| Generated URLs behind the edge | Right by itself. | Right with `brewless_laravel::run`, or when the edge sends `X-Forwarded-Host`. |
| A forged `X-Forwarded-Host` | Ignored. | Ignored with `run`; refused with a 400 without it. |
| Visitor's address without the secret | No address at all. | The address Scaleway's front end saw. |
| Test address | Routed as the host of `APP_URL`, a `__Host-` session cookie. | Answered as itself; the session cookie keeps its name. |
| Wrong ops secrets | Counted and logged. | Not counted. |
| Mail | Any Laravel mailer. | `smtp` through this package, next to the framework's Resend, SES and log. |

## Not there

Parts of the PHP package this crate does not have: signed jobs on the `database` queue, antivirus, capacity boosts,
edge publish and redirects, tenant databases, mail events (`/_ops/mail-events`) and mail copies,
sending crawlers away from the container's address, `security.txt`, the Redis certificate of a
cache at Scaleway, persistent database connections, tinker, WebMCP, counting failed attempts on
the ops secret, a session only when needed, and the checks on a page that asked who is signed in.

Limits of the framework (`laravel-rust` 0.1.2 to 0.3.0) that shape this package:

- **No hook before the kernel reads the forwarded headers.** That is why `run` sends a request
  through the application a second time. The hook that would make it unnecessary is described
  in [docs/upstream-edge-hook.md](docs/upstream-edge-hook.md).
- **The address of `Request::ip()` cannot be set by a package.** The kernel keeps it in a type
  a package cannot name; the second pass is the only way to correct it.
- **A command dies with its request.** The framework stops a process when the request that
  started it is dropped, so a release whose caller hangs up is cut short.
- **The failed jobs and the schedule have no public API.** They are read from what
  `queue:failed` and `schedule:list --json` print.

## Development

Rust is not installed on the host; everything runs in Docker:

```sh
docker run --rm -v "$PWD/..":/work -w /work/brewless-laravel-rust rustdev:proef cargo test
docker run --rm -v "$PWD/..":/work -w /work/brewless-laravel-rust rustdev:proef \
    sh -c 'rustup component add clippy && cargo clippy --all-targets -- -D warnings'
```

### Releasing

Set the version in `Cargo.toml` and give it a heading in `CHANGELOG.md`, merge to `main`, then push the
tag `vX.Y.Z`. The `Release` workflow checks that the tag, `Cargo.toml` and the changelog agree, runs the
tests and publishes the crate to crates.io with the repository secret `CARGO_REGISTRY_TOKEN`.
