# brewless-laravel

Runs a [Laravel for Rust](https://laravel.com/rust) application on
[Brewless](https://brewless.eu): serverless containers at Scaleway behind the bunny.net edge.
It is the Rust counterpart of the PHP package `brewless/laravel`. It answers the routes
Brewless calls (release, command, schedule, queue, status), believes the edge in front of the
application and nobody else, lets the edge keep public pages, and sends mail over SMTP.

Built and tested against `laravel-rust` 0.1.2 and 0.1.3. Rust 1.99 or newer.

## Installing it

```toml
[dependencies]
brewless-laravel = "0.2"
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

The provider adds four global middleware in front of the framework's own, in this order:
`TrustEdge`, `PreviewHost`, `OpsRoutes`, `CacheAtEdge`. It tells the framework's host check which
hosts the application answers for, hands the `sqs` queue connection the key of a queue at
Scaleway, and adds the `smtp` mailer.

### Ops routes (`OpsRoutes`)

Answered only with the ops secret, in the header `X-Brewless-Ops` or in the JSON body as `secret`,
compared in constant time. Without the secret, or on a container started without one, the request
is passed on untouched: it gets the application's own 404, exactly like any address that does not
exist. Every answer is JSON with `ok`, in the shapes of the PHP package.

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
refused, here and on `/_ops/command`.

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
  "signed_jobs": false,
  "edge_secrets": 1,
  "now": "2026-12-01T21:17:40+00:00",
  "package": "brewless-laravel",
  "package_version": "0.2.1",
  "framework": "laravel-rust",
  "framework_version": "0.1.2"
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
- `signed_jobs` is always `false`: see "How it differs". While the default queue connection is
  `sqs`, the `schedule` key is left out and the same list is given as `tasks`. Brewless calls a
  worker from the queue itself, one job per call, when the status names `schedule` and the
  jobs are on a queue at the provider; this package cannot run one job from such a call, so it
  keeps Brewless looking in every minute, as a version of the PHP package that does not sign
  jobs does.
- When `schedule:list --json` fails (a task with no occurrence within four years stops it),
  `schedule` is left out as well.

The routes are answered by middleware, before the framework checks the host, so they work on the
container's own address. They need no session, cookie or CSRF token and are not bound to the 30
seconds a route gets.

### Trust in the edge (`TrustEdge`)

The edge sends the visitor's hostname in `Cdn-Host` (or `X-Forwarded-Host`) and the edge secret
in `X-Brewless-Edge`. With `BREWLESS_EDGE_SECRET` or `BREWLESS_EDGE_SECRET_PREVIOUS`, and only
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
application's trusted proxies alone.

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

A GET or HEAD without `Cookie` and `Authorization`, answered with 200, 301, 308, 404 or 410,
without `Set-Cookie`, without a `Cache-Control` of its own and varying on nothing (but
`Accept-Encoding`), gets `Cache-Control: public, max-age=0, s-maxage=<seconds>`. Never on
`/_ops/*`.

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
| `RELEASE` | The release number, reported by `/_ops/status`. |
| `APP_URL` | Read through the framework's own configuration. |
| `SQS_ACCESS_KEY_ID`, `SQS_SECRET_ACCESS_KEY` | The key of the queue, for the `sqs` connection only. Both, or neither. |
| `SQS_ENDPOINT` | The endpoint of the queue (`https://sqs.mnq.fr-par.scaleway.com`). |
| `SQS_REGION` | The region of the queue, when it is not `AWS_DEFAULT_REGION`. |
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

Without it: `brewless-laravel = { version = "0.2", default-features = false }`.

## How it differs from brewless/laravel

| | brewless/laravel (PHP) | brewless-laravel (Rust) |
| --- | --- | --- |
| A command | Runs inside the request (`Artisan::call`). | Starts the application's own executable; a command that is not defined ends with the console's own error and exit code. |
| Schedule time zone | `Europe/Amsterdam` unless `SCHEDULE_TIMEZONE` says otherwise. | Always `UTC`: the framework's scheduler has no time zone. `SCHEDULE_TIMEZONE` is not read. |
| Queue tries | `--tries=3` on every call. | The job's own `tries`; the worker has no such option. |
| Signed jobs (a queue trigger that delivers one job per call) | Yes. | No: the framework cannot be handed one job to run. `signed_jobs` is `false` and `schedule` is left out on `sqs`, so Brewless looks in every minute. |
| `failed[].failed_at`, heartbeats | The application's time zone. | UTC. |
| Heartbeat store | A cache store (`BREWLESS_HEARTBEAT_STORE`, `file`). | A file in `storage/framework`; the variable is not read. |
| Generated URLs behind the edge | Right by itself. | Right with `brewless_laravel::run`, or when the edge sends `X-Forwarded-Host`. |
| A forged `X-Forwarded-Host` | Ignored. | Ignored with `run`; refused with a 400 without it. |
| Visitor's address without the secret | No address at all. | The address Scaleway's front end saw. |
| Test address | Routed as the host of `APP_URL`, a `__Host-` session cookie. | Answered as itself; the session cookie keeps its name. |
| Wrong ops secrets | Counted and logged. | Not counted. |
| Mail | Any Laravel mailer. | `smtp` through this package, next to the framework's Resend, SES and log. |

## Not there

Parts of the PHP package this crate does not have: signed queue jobs, antivirus, capacity boosts,
edge publish and redirects, tenant databases, mail events (`/_ops/mail-events`) and mail copies,
sending crawlers away from the container's address, `security.txt`, the Redis certificate of a
cache at Scaleway, persistent database connections, tinker, WebMCP, counting failed attempts on
the ops secret, a session only when needed, and the checks on a page that asked who is signed in.

Limits of the framework (`laravel-rust` 0.1.2 and 0.1.3) that shape this package:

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
