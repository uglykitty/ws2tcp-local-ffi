# Changelog

## 0.11.0 - 2027-01-02

- Upgrade to core 0.15.1 with all-domain TUN Fake-IP and flow-time routing.
- Accept direct mode, connection deadlines and opt-in domain learning in JSON.
- Add `ws2tcp_learning_report` for local statistics, review, export and clearing.
- Include request IDs and target addresses in callback logs.

## 0.10.0 - 2026-12-31

### Added

- **`fake_ip_family` in the `config_json`** selects which address families are synthesized
  for proxied names: `"dual"` (the default when absent), `"ipv4"` or `"ipv6"`. The legacy
  key `dns_family` is accepted as an alias. Direct DNS queries always pass through
  unchanged. Requires `ws2tcp-local-core` 0.13.0.

### Changed

- Updated `ws2tcp-local-core` to 0.13.0: a closed TUN TCP/UDP receive stream now fails
  the TUN service instead of silently stalling it, and UDP reception stays alive after
  malformed packets (`ws2tcp-netstack` 0.3.0).

## 0.9.0 - 2026-12-27

- Use core 0.12.0 for dual-stack TUN, rule-aware DNS and Linux and Windows Fake-IP routes in auto mode.

## 0.8.1 - 2026-12-26

### Fixed

- SOCKS5 UDP forwarding now works for LAN clients. The relay uses the interface reached by the TCP connection and accepts datagrams only from the associated client.

## 0.8.0 - 2026-10-12

### Added

- **`gfwlist_urls` in the `config_json`** lists where the gfwlist is downloaded from, tried in
  order. It replaces the built-in list: the built-in URLs are not tried after it. Missing, empty
  or only blank entries: the built-in list. Requires `ws2tcp-local-core` 0.10.0.
- **`ws2tcp_default_gfwlist_urls`** returns the built-in gfwlist URLs, one per line, as a static
  string, for frontends to show.

## 0.7.0 - 2026-10-10

### Changed

- **The `config_json` takes the HTTP/3 mode in `http3`, and `http3_only` is gone.** `http3` is
  `"off"` (default), `"on"` (HTTP/3 first, TCP as the fallback) or `"only"` (the former
  `http3_only: true`: no fallback). `true` and `false` still work, as `"on"` and `"off"`. A
  leftover `http3_only` is ignored, so a caller that sent `http3_only: true` must send
  `http3: "only"` instead. Requires `ws2tcp-local-core` 0.9.0.

## 0.6.0 - 2026-10-10

### Added

- **`ws2tcp_set_http3_mode(handle, mode)`** changes how tunnels use HTTP/3 while the proxy runs:
  `"off"`, `"on"` (HTTP/3 first, TCP as the fallback) or `"only"` (the `http3_only` of the config
  JSON). It applies to tunnels opened afterwards. `"on"` and `"only"` fail, with the reason in
  `ws2tcp_last_error`, when the gateway is not a `wss://` URL or an `upstream_proxy` is set.
  Requires `ws2tcp-local-core` 0.7.0.

## 0.5.0 - 2026-10-10

### Added

- The `config_json` accepts `http3_only` (default `false`): like `http3`, but with no HTTP/1.1
  fallback. When HTTP/3 does not work, tunnels fail. A `ws://` gateway or an `upstream_proxy`
  with it stops the proxy with an error. It implies `http3`. Requires `ws2tcp-local-core` 0.6.0.

## 0.4.1 - 2026-10-10

### Changed

- Updated `ws2tcp-local-core` to 0.5.1.

## 0.4.0 - 2026-10-08

### Added

- The `config_json` accepts `http3` (default `false`): gateway tunnels are opened as WebSocket
  over HTTP/3 (RFC 9220), falling back to HTTP/1.1 over TCP when that fails. Only for `wss://`
  gateways, and ignored with an `upstream_proxy`. The proxy logs show the transport each
  tunnel took (`transport="quic"` or `"tcp"`). Requires `ws2tcp-local-core` 0.5.0.
- SOCKS5 `UDP ASSOCIATE` on the `socks_listen` port, from `ws2tcp-local-core` 0.4.0.

## 0.3.1 - 2026-09-21

### Fixed

- `upstream_proxy` now applies to all outgoing connections: the requests that a routing rule sends
  direct and the rule list downloads go through the proxy too, not only the connections to the
  gateway. Requires `ws2tcp-local-core` 0.3.1.

## 0.3.0 - 2026-09-21

### Added

- The `config_json` accepts `upstream_proxy`, the URL of a proxy server that every connection
  to the gateway goes through: `http://`, `socks5h://` (the proxy resolves hostnames) or
  `socks5://` (hostnames are resolved locally), optionally with `user:pass@` credentials.
  Missing or blank means no proxy; an invalid URL makes `ws2tcp_start` fail. Errors name the
  proxy but never show its credentials. Requires the matching `ws2tcp-local-core`.

## 0.2.0 - 2026-09-20

### Added

- The `config_json` accepts `auth_mode`, `"token"` (the default) or `"basic"`. `"token"` sends
  no health check and logs in once for a short-lived access token that is renewed
  automatically in the background; it needs credentials in `basic_auth` and a gateway with
  token authentication, and a failed login is reported as
  `WS2TCP_ERROR_KIND_GATEWAY_CHECK_FAILED` (or `WS2TCP_ERROR_KIND_AUTH_FAILED` for rejected
  credentials). `"basic"`, a health check and Basic Auth on every connection, is kept for
  compatibility and is to be phased out. Requires the matching `ws2tcp-local-core`.

### Changed

- **The default authentication is now `"token"`.** A gateway without token authentication
  needs `"auth_mode": "basic"`, or startup fails with
  `WS2TCP_ERROR_KIND_GATEWAY_CHECK_FAILED`. Frontends that embed this library and talk to
  older routers must set it.
- **Without `basic_auth` nothing is sent at startup any more:** authentication is not
  enabled, so the health check is skipped and the proxy starts right away.

## 0.1.8 - 2026-09-19

### Added

- `ws2tcp_last_error_kind` and the `Ws2TcpErrorKind` enum tell what the error
  from `ws2tcp_last_error` is: `WS2TCP_ERROR_KIND_AUTH_FAILED` when the gateway
  rejected the Basic Auth credentials (or needs them and none were given),
  `WS2TCP_ERROR_KIND_GATEWAY_CHECK_FAILED` when the gateway is unreachable, times
  out, or is not a `ws2tcp-router` with the `/` health check, and
  `WS2TCP_ERROR_KIND_OTHER` for anything else.

### Changed

- The proxy now checks the gateway before serving (see `ws2tcp-local-core`
  0.1.9). `ws2tcp_start` still returns right away, so a failed check shows up
  as the proxy stopping: `ws2tcp_status` turns `WS2TCP_STATUS_STOPPED`, and
  `ws2tcp_last_error` / `ws2tcp_last_error_kind` describe the failure. The
  token the gateway returns is sent on every tunnel request next to Basic Auth.
- Requires `ws2tcp-local-core` 0.1.9 and a `ws2tcp-router` with the `/` health
  check (0.1.17 or later).

## 0.1.7 - 2026-09-19

### Changed

- `config_json` accepts an optional `headers` object (e.g.
  `{"User-Agent": "ws2tcp-local-qt/0.3.3"}`) that is sent on the gateway
  websocket handshake, replacing `client_label`. A default
  `User-Agent: ws2tcp-local-ffi/<version>` is sent unless overridden.
- Requires `ws2tcp-local-core` 0.1.8.

## 0.1.6 - 2026-09-17

### Added

- `FfiSettings` accepts an optional `client_label` field in `config_json`,
  identifying the embedding frontend (e.g. `ws2tcp-local-qt/0.3.2`) in the
  `User-Agent` sent with gfwlist HTTP requests. Defaults to
  `ws2tcp-local-ffi/0.1.6` when the caller does not set one.
- Passed through the optional `socks_listen` setting, keeping
  `FfiSettings`/`Settings` in sync with `ws2tcp-local-core`'s local SOCKS5
  (socks5h) listener so FFI callers can enable it via `config_json`.

### Changed

- Updated `ws2tcp-local-core` to 0.1.7.

## 0.1.5 - 2026-09-07

### Removed

- Removed `ws2tcp_init_logging`, the stdout/fmt-based logging entry point.
  It raced with `ws2tcp_set_log_callback`'s callback-based subscriber for
  `tracing`'s process-global dispatcher, and no frontend (the Qt GUI included)
  called it. Use `ws2tcp_set_log_callback` to receive log lines.

### Changed

- Updated `ws2tcp-local-core` to 0.1.5.

## 0.1.4 - 2026-09-05

### Changed

- Updated `ws2tcp-local-core` to 0.1.4. Gfwlist is now downloaded from the
  primary mirror
  `https://wangguofang.net/raw.githubusercontent.com/gfwlist/gfwlist/refs/heads/master/gfwlist.txt`
  first, falling back to GitLab when the primary URL is unreachable.

## 0.1.3 - 2026-08-24

### Changed

- Replaced the JSON `verify_server_certificate` setting with `insecure`.
- Updated `ws2tcp-local-core` to 0.1.3 and enabled TLS server certificate
  verification by default.

## 0.1.2 - 2026-07-14

### Changed

- Updated `ws2tcp-local-core` to 0.1.2 so automatic routing falls back to an
  in-memory gfwlist cache when the platform disk cache is unavailable.

## 0.1.5 - 2026-07-08

### Changed

- Changed auto proxy rule loading from startup-only loading to periodic hot reload.
- Added configurable rule refresh interval with `--rule-refresh-interval-secs` and `rule_refresh_interval_secs`; the default is 60 seconds.
- Kept gfwlist downloads conditional on remote `Last-Modified` changes so unchanged lists continue to use the local cache.
- Added hot reload for custom domain rules using the custom rules file modification time.
- Changed auto mode fallback behavior to route directly when rules are unavailable, while still proxying only hosts matched by loaded rules.
- Replaced active routing rules atomically on successful refresh and kept the previous active rules when refresh fails.
- Updated English and Chinese documentation plus the example TOML configuration for the new rule refresh behavior.
