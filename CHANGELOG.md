# Changelog

All notable changes to this project are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Native AXP `1.0` Unix-socket server via `axp-browser serve` supporting `browser.open`, `browser.observe`, `browser.find`, `browser.query`, `browser.act`, `browser.batch`, `browser.wait`, `browser.capture`, `browser.transfer`, `browser.control`, and `browser.close`.
- Site-isolated multi-process renderer supervision (`--multiprocess`) with strict Linux sandboxing (`--sandbox`: user namespaces, `pivot_root`, Landlock, capability drops, and seccomp-bpf) and persistent per-profile cookie and `localStorage` storage (`--data-dir`, `--profile`).
- Standalone Rust client SDK (`axp-browser-client`) for calling AXP `1.0` browser capabilities over a local Unix socket.
- Live presentation sideband viewer CLI (`axp-browser viewer --sideband <path> --token <token> [--dump-ppm <path>] [--max-frames <n>]`).
- Embedded pure-Rust web engine supporting HTML parsing, open and closed Shadow DOM, CSS cascade with Block/Flexbox/Grid layout, `Canvas2D`, image decoding, and software vector rendering with bundled **Orlo Sans** and **Orlo Mono** fonts (SIL Open Font License 1.1).
- Scoped JavaScript runtime supporting `DOMContentLoaded`, `fetch()` (with binary `ArrayBuffer`, `credentials` modes, `AbortSignal.timeout()`, `Response.clone()`, `Response.bytes()`, and `Response.bodyUsed`), `XMLHttpRequest` (`arraybuffer`, `json`, `text`, `timeout`, `withCredentials`, `overrideMimeType`, response headers), `DOMException`, `MutationObserver`, and origin-scoped `localStorage` and `sessionStorage`.
- Hardened HTTP/1.1 and HTTP/2 client with TLS, pinned SSRF IP filtering, schemeful `SameSite`/`Max-Age`/`Expires` cookies, CORS `Access-Control-Expose-Headers` and `OPTIONS` preflight enforcement, and bounded parallel subresource streaming.
- Deterministic loopback fixture runner (`axp-browser bench-core --portal <url> --fixture <id>`) covering `B01` through `B12`.

### Changed

- Raised minimum supported Rust version to `1.89`.
- Rewrote project documentation for public readability and accurate CLI usage.

### Fixed

- Inline scripts now run after the external scripts before them, so pages that load a library and then use it show their content. A script that fails to load no longer holds back the rest.
- Settled `browser.observe` reads now run the page's timers and load scripts the page added while waiting, so content that appears shortly after load is included.
- Scripts that a page adds by setting `src` on a new `script` element are now loaded and run. Setting `type` this way also works.
- `browser.observe` now reports how many nodes were left out of a long page instead of reporting zero.
- One-shot commands such as `axp-browser extract` and `axp-browser screenshot` return as soon as the page is done instead of always waiting two more seconds.
