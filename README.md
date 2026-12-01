# brewless-laravel

Runs a [Laravel for Rust](https://laravel.com/rust) application on Brewless.
It is the Rust counterpart of the PHP package `brewless/laravel`, as a trial (BL-409): the ops
routes Brewless calls, trust in the edge in front of the application, and the header that lets the
edge keep public pages. Built against `laravel-rust` 0.1.2.

## Registering it

One line in `src/app.rs`:

```rust
Application::configure()
    .with_providers(|providers| {
        providers.add(brewless_laravel::BrewlessServiceProvider);
    })
```

The provider adds three global middleware in front of the framework's own, in this order, and
tells the framework's host check which hosts the application answers for.

## What it does

### Ops routes (`OpsRoutes`)

Answered only with the ops secret, in the header `X-Brewless-Ops` or in the JSON body as `secret`,
compared in constant time. Without the secret, or on a container started without one, the request
is passed on untouched: it gets the application's own 404, exactly like any address that does not
exist. The answers have the shapes of the PHP package.

| Route | Body | Answer |
| --- | --- | --- |
| `POST /_ops/migrate` | `{"commands": ["migrate --force", ...]}` | `{"ok": true, "commands": {"<command>": "<output>"}, "seconds": 0.12}` |
| `POST /_ops/migrate` | no `commands` | runs `migrate --force`: `{"ok": true, "migrate": "<output>", "seconds": 0.12}` |
| `POST /_ops/command` | `{"command": "route:list"}` | `{"ok": true, "exit_code": 0, "output": "...", "seconds": 0.04, "refused": false}` |
| `GET /_ops/status` | | `{"ok": true, "release", "schedule_heartbeat", "queue_heartbeat", "jobs_waiting", "jobs_failed", "failed", "schedule", "edge_secrets", "now", ...}` |
| `POST /` | `{"secret": "...", "task": "tick"}` | `{"ok": true, "schedule": {"output": "", "seconds": 0.0}, "queue": {"output": "", "seconds": 0.0}}` |

A command runs as the application's own executable (`std::env::current_exe()`) with the command's
arguments, in the application's directory, without a shell and with `--no-interaction`. A leading
`php artisan` is dropped, because Brewless sends commands the way a Laravel PHP project writes
them. Standard output and standard error come back as one text, cut off at 100,000 characters.

A release stops at the first command that does not end with exit code 0, and answers `500` with
`{"ok": false, "error": "Release command \"...\" ended with exit code 1."}`. Commands that never
end (`serve`, `queue:work`, ...) or throw data away (`migrate:fresh`, `db:wipe`, ...) are refused.

The routes are answered by middleware, before the framework checks the host, so they work on the
container's own address. They need no session, cookie or CSRF token and are not bound to the 30
seconds a route gets; a command may take 15 minutes.

### Trust in the edge (`TrustEdge`)

The edge sends the visitor's hostname in `Cdn-Host` and the edge secret in `X-Brewless-Edge`. With
`BREWLESS_EDGE_SECRET` or `BREWLESS_EDGE_SECRET_PREVIOUS`, and only then, the request is taken as
HTTPS on that hostname, when the hostname is one of `BREWLESS_DOMAINS` or a subdomain of one. A
request on the container's own address (`<name>.functions.fnc.<region>.scw.cloud`) is taken as
HTTPS too. The framework's host check is told to answer for every domain in `BREWLESS_DOMAINS`,
the host of `APP_URL`, their subdomains, and the container's address in `fr-par`, `nl-ams` and
`pl-waw`.

Three limits of `laravel-rust` 0.1.2 a package cannot get around, see "Not there yet".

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

## Environment

| Variable | Meaning |
| --- | --- |
| `BREWLESS_OPS_SECRET` | The ops secret. Not set: no ops routes. |
| `BREWLESS_EDGE_SECRET` | The edge secret in force. |
| `BREWLESS_EDGE_SECRET_PREVIOUS` | The one before it, while Brewless replaces it. |
| `BREWLESS_DOMAINS` | The application's domains, comma separated. Not set: the host of `APP_URL`. |
| `BREWLESS_EDGE_HOPS` | Entries the edge writes in `X-Forwarded-For` (2). |
| `BREWLESS_EDGE_CACHE` | Seconds for `s-maxage` (3600). `0` turns it off. Read as PHP reads `(int)`. |
| `RELEASE` | The release number, reported by `/_ops/status`. |
| `APP_URL` | Read through the framework's own configuration. |

The framework reads a variable that is set to nothing as one that is not set, so
`BREWLESS_EDGE_CACHE=` means an hour here, where the PHP package turns the cache off.

## Not there yet

Limits of the framework (`laravel-rust` 0.1.2, the same in 0.1.3):

- **Generated URLs do not follow the edge.** The kernel works out the request's origin once,
  before any middleware runs, and `laravel::url::to()`, route URLs and redirects built from them
  use that copy. `Request::url()`, `host()` and `is_secure()` read the headers again and are
  right. Behind the edge a generated URL still names the container's own address over `http`.
- **The visitor's address cannot be set.** Without trusted proxies the kernel removes
  `X-Forwarded-For` before any middleware sees it. With trusted proxies it picks the address
  itself and keeps it in a type a package cannot name. `Request::ip()` is the provider's front
  end (or, with trusted proxies, the last edge server). When the header does reach the package,
  the address the PHP package would pick is offered as `request.extension::<VisitorAddress>()`.
- **A command dies with its request.** The framework stops a process when the request that
  started it is dropped, so a release whose caller hangs up is cut short.

Left out of the trial on purpose: the scheduler and queue runs (`/_ops/schedule`, `/_ops/queue`,
`/_ops/queue/retry`; the trigger answers as a task with nothing to do), signed queue jobs, mail,
antivirus, capacity, edge publish, tenant databases, the preview host, sending crawlers away from
the container's address, tinker, counting failed attempts on the ops secret, and the PHP
package's checks on a started session and on a page that asked who is signed in.

## Development

Rust is not installed on the host; everything runs in Docker:

```sh
docker run --rm -v "$PWD/..":/work -w /work/brewless-laravel-rust rustdev:proef cargo test
docker run --rm -v "$PWD/..":/work -w /work/brewless-laravel-rust rustdev:proef \
    sh -c 'rustup component add clippy && cargo clippy --all-targets -- -D warnings'
```
