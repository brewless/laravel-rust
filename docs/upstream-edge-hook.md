# A hook to decide, per request, whether forwarded headers are believed

For an issue at `laravel/rust-framework`. Written against `laravel-rust` 0.1.2 and 0.1.3.

## The situation

Trusted proxies are configured as a list of networks (`middleware.trust_proxies([...])`). The
kernel applies them first, before any middleware runs (`foundation/kernel.rs`, `handle`):

```rust
kernel.proxies.apply(&mut request);          // strips or keeps X-Forwarded-*, picks the client
// ...
let origin = origin(request.headers(), request.uri());
let context = Context::new(app, Some(RequestState::new(&request, origin)));
```

From then on the origin is fixed for the request: `laravel::url::to`, route URLs, signed URLs,
`Redirect` targets built from them, `storage::Disk::url` and the Inertia head all read
`Context::origin()`. The client address is fixed as well: `Request::ip()` reads the private
`TrustedClient` extension that `TrustProxies::apply` inserted.

That works when "which proxy sent this" can be answered from the peer address. On several
serverless platforms it cannot:

- On Scaleway Serverless Containers every request reaches the process from a sidecar on
  `127.0.0.1`. Measured: `Request::ip()` is `127.0.0.1` for every visitor.
- The container has a public address of its own, so anyone can send it `X-Forwarded-Host`. It
  arrives from the same `127.0.0.1` as a request that came through the CDN in front.
- What tells the two apart is a shared secret the CDN adds as a request header. The CDN also
  names the visitor's hostname in a header of its own (`Cdn-Host`), not in `X-Forwarded-Host`.

So an application behind such a platform has two choices today, and both are wrong:

1. Trust nothing: generated URLs name the container's own address over `http`
   (`http://<container>.functions.fnc.fr-par.scw.cloud/hello`), and `Request::ip()` is
   `127.0.0.1`. Login redirects, signed URLs and per-visitor rate limits break.
2. Trust `127.0.0.1`: anyone who calls the container directly chooses the hostname in every
   generated URL (a password reset link to their own domain) and their own address.

## What a package can and cannot do today

- A global middleware can rewrite `Host` and the forwarded headers, and `Request::url()`,
  `host()` and `is_secure()` then answer correctly, because they read the headers again. The
  context's origin does not change: it was computed before the middleware ran.
- `TrustedClient` is `pub(crate)`. A middleware can neither replace nor remove it, so once any
  proxy is trusted `Request::ip()` cannot be corrected.
- `ServiceProvider::boot` receives a `Container`, not the `Application`, and `Application` has
  no way to wrap its router. A tower layer outside the kernel is only possible through
  `Application::into_router()`, which gives up `Application::run()`: the `serve` command, its
  connection limit, graceful shutdown, ticks and the wait for background work.

The workaround we ship (`brewless-laravel` 0.2): the application hands a clone of its own
router to the package (`application.clone().into_router()`), and the package's first global
middleware, after it has checked the secret and rewritten the headers, sends the request
through that router a second time. The kernel then runs twice per request. It works, and it
should not be necessary.

## The hook that is missing

Any one of these would do. In order of preference:

1. **A callback that runs in the kernel before `TrustProxies::apply`**, with the raw request:

   ```rust
   middleware.before_proxies(|request: &mut http::Request<Body>| {
       // check a shared secret, rewrite or remove forwarded headers
   });
   ```

   A package registers it from `ServiceProvider::register`. Everything after it (trusted
   proxies, origin, client address) works as it does now, on headers that were checked.

2. **A predicate next to the networks**: `middleware.trust_proxies_when(|request| ...)`, so
   "trusted" can depend on a header as well as on the peer. This covers the secret, not the
   CDN's own header for the hostname.

3. **Layers outside the kernel**: `ApplicationBuilder::with_layer(impl tower::Layer<...>)`, or
   `Application::map_router(|router| router.layer(...))`, applied by `run()` and `serve()`.
   Useful beyond proxies.

Two smaller things would help on their own:

- A public way to set the client address from middleware (make `TrustedClient` constructible,
  or add `Request::set_ip`).
- A way to set the context's origin for the rest of the request, the counterpart of Laravel's
  `URL::forceRootUrl()`.

## Not asked for

No change to the default: an application that trusts no proxies stays as safe as it is.
