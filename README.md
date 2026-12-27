# ws2tcp-local-ffi

C ABI adapter for `ws2tcp-local-core`.

This crate builds `cdylib`, `staticlib`, and `rlib` artifacts for embedding the
proxy service in native applications such as the Qt GUI.

## Build

`ws2tcp-local-core` is included as a git submodule. Clone with submodules, or
initialize them in an existing checkout:

```bash
git clone --recursive https://github.com/uglykitty/ws2tcp-local-ffi.git
# or, in an existing checkout:
git submodule update --init

cargo build
```

The public C header is available at
[`include/ws2tcp_local_ffi.h`](include/ws2tcp_local_ffi.h).

## TUN configuration

On Windows and Linux, `ws2tcp_start` accepts an optional `tun` object in
the JSON configuration. Omitting it keeps the existing proxy-only behavior.
An empty object enables dual-stack capture with the default addresses.

```json
{
  "gateway": "wss://example.com/tunnel",
  "proxy_mode": "auto",
  "tun": {
    "address": "198.18.0.1",
    "address6": "fd53:7773:3274::1",
    "no_http": false
  }
}
```

Replace the example gateway. A `tun` object (even `{}`) enables Fake-IP and port 53
interception using system DNS detected at startup. Legacy `dns_hijack` and
`fake_ip` values are ignored. The HTTP listener
remains enabled unless `no_http` is true. On Windows, set `tun.service` to true
to use the installed GUI service with the default interface addresses as the
authorized user. The default direct mode requires Administrator privileges and
`wintun.dll` beside the executable. Linux requires access to `/dev/net/tun`
and CAP_NET_ADMIN. Call `ws2tcp_stop`
before changing the adapter settings or unloading the library.

## Startup check

`ws2tcp_start` returns as soon as the proxy task is spawned. The task first checks
the gateway, so a wrong password (or an unusable gateway) shows up a moment later
as the proxy stopping. Poll `ws2tcp_status`; once it reports
`WS2TCP_STATUS_STOPPED`, `ws2tcp_last_error` has the message and
`ws2tcp_last_error_kind` says what happened:

```c
if (ws2tcp_status(handle) == WS2TCP_STATUS_STOPPED &&
    ws2tcp_last_error_kind(handle) == WS2TCP_ERROR_KIND_AUTH_FAILED) {
  /* Ask the user to check the credentials. */
}
```

## License

MIT. See [`LICENSE`](LICENSE).
