# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

A Rust port of `flaresolverr-go`, and a drop-in replacement for it: a FlareSolverr-compatible HTTP service that
drives a real browser through Cloudflare and DDoS-Guard challenges. Endpoints, JSON fields, error messages,
`init.yaml` keys, environment variables and flags are a contract with existing clients, who match on some of the
messages (`Challenge solved!`, `Error solving the challenge. Timeout after 60 seconds.`).

## Commands

```bash
cargo run -- -host 127.0.0.1 -port 8191      # flags in Go syntax, also --port=8191
cargo clippy --all-targets && cargo fmt
cargo test --lib                             # fast, no browser
cargo test --lib sessions::                  # one module; a full test name runs one test
cargo test --test browser -- --ignored       # real Chrome and Firefox, about a minute
LOG_LEVEL=debug cargo test --test browser -- --ignored direct::clicks --nocapture
./build-all.sh linux-amd64                   # static release binary in dist/, needs cargo-zigbuild and zig
docker build -t fsr . && .github/smoke-image.sh fsr    # Podman: build --format docker, ENGINE=podman
```

CI runs the format check, clippy with `-D warnings`, the tests without a browser, all builds and the smoke test of the
image. The release workflow calls it for the commit of the tag and publishes what it built. `build-all.sh` owns the list of platforms.

`tests/browser.rs` needs no network: the test server is the proxy of the browsers and plays every site, including a
fake Turnstile widget in closed shadow roots. Run it after any change below `src/browser/`. It cannot tell whether
the real Cloudflare lets a browser through; that takes a protected site and somebody to look.

## Architecture

A `/v1` request goes `server` → `service` (commands, validation, error texts) → `sessions` or a browser of its own →
`browser::factory` (picks backend, browser and driver) → `browser::client::launch` → `browser::resolve`.

**Backends.** `resolve::resolve_page` is the one pipeline for all browsers, written against the trait `Page`.
`client::Backend` adds start, tidy and close to it. There are two implementations:

- `chromium::Chromium<E>`, generic over the small trait `Engine`, which is either chromedriver (default) or DevTools
  directly (only when there is no chromedriver). `chromium/solver.rs` works on `Engine`, so both solve alike.
- `geckodriver::Geckodriver` for Firefox and Camoufox. It has its own, simpler solver.

`turnstile.solve` runs through the same pipeline but opens no page of the site: `widget.rs` empties a quiet page of
the host and renders the widget there.

`w3c/` is the WebDriver client that both drivers share, `rpc.rs` the DevTools/BiDi websocket. `common.rs`,
`targets.rs` and `js/` hold the challenge markers, the choice of what to click, and the page scripts.

**Forwarding.** `server::forwarded` takes every request with `x-hostname` before the routes see it, whatever its path.
`forward.rs` sends it with plain HTTP and asks for a browser only after a challenge; `clearance.rs` keeps the cookies of
solved challenges for it and for `useCache`. `forward::refusal` tells a challenge from the site's own 403.
Cookies count for the public address the browser had, and behind some providers that depends on which address of the site
it connected to. So `send_cleared` tries all of them and remembers the one that accepts.

**Cancellation.** `ctx.run(future)` cancels by dropping the future, on a timeout or when the client hangs up. So
cleanup never runs inside it: `launch` and `Running` call `close`/`tidy` outside, with their own limits. A backend's
`start` must store every process and directory in `self` before the next `await`, or a cancelled start leaks it. The
`/v1` handler runs its work in a separate task for the same reason: hyper drops the handler when the client leaves.

**Processes and directories.** Every browser has its own profile directory with an owner file (`transient.rs`).
Children die with this program (`process::end_with_us`, tied to the runtime's worker threads, so no
`block_in_place`). A start removes what dead processes left, and `orphan.rs` kills browsers by their exact profile
path, never by program name.

**Settings.** `config/mod.rs` has defaults and precedence. `config/file.rs` edits single values in `init.yaml` and
keeps every other byte, because the comments are the documentation. A new setting needs an entry in `Config`,
`fields()`, `apply_env`, `settings::Settings`, `settings.html` and `init.yaml`. Saving settings applies them at once
and closes all sessions; only host and port need a restart.

## Things that look wrong but are not

- **The user agent seen in a browser must never become a launch flag.** `--user-agent`, even with the browser's own
  value, was measured to make the challenge fail. `Service::user_agent` is only for `GET /`; only a configured
  `startup_user_agent` reaches a browser.
- On Linux `headless: true` means a visible browser on Xvfb or `$DISPLAY`. Real headless mode is the fallback.
- An unusable proxy is an error. Never go on without it: the traffic would leave over the real IP.
- With a proxy, Chrome gets `--webrtc-ip-handling-policy`. The better known `--force-webrtc-ip-handling-policy` was
  measured to do nothing: WebRTC still went past the proxy.
- `--no-zygote` keeps every finished renderer alive (some 230 MB each). Do not add it.
- `--disable-backgrounding-occluded-windows` is needed when Chrome is started directly: its window is off-screen, and
  pages would otherwise be hidden and never answer mouse events.
- `js/widget.js` avoids `document.open()` and inline scripts: the first silences a widget script that the page has
  loaded, the second is forbidden by the content policy of many sites. Both were seen on real pages.
- A failed solve with `returnOnlyCookies` is a success if there is a clearance cookie: behind the challenge was a
  file, and the browser keeps showing the challenge.
- The feature `http2` of reqwest is needed for forwarding: Cloudflare turned away the same cookies over HTTP/1.1.
- `CHALLENGE_SELECTORS` may only contain what disappears once a challenge is solved, because the check is also the
  end of the solver's loop.
- The cache, the scratch directories and the owner file carry the name `flaresolverr-go` on purpose: both programs
  share downloaded drivers and clean up after each other.

README and other texts for users are in Russian; code, comments and this file are in English.
