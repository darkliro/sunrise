# Running Sunrise behind a proxy

Sunrise can sit behind a proxy such as [Velocity](https://papermc.io/software/velocity) without exposing the
backend directly to players. Two independent features are available, both **off by default**:

- **PROXY protocol v1/v2** ([HAProxy's specification](https://www.haproxy.org/download/2.9/doc/proxy-protocol.txt))
  carries the real client address on the TCP connection from a trusted load balancer or proxy.
- **Velocity modern forwarding** authenticates the proxy's `velocity:player_info` login answer with an HMAC-SHA256
  and takes the player's UUID, name, properties and address from that signed answer.

Configuration lives in `server.toml` under `[proxy]` (see [api/server-reference.md](api/server-reference.md#proxy)
for the generated reference and [server.md](server.md) for the server design):

```toml
[proxy]
proxy_protocol = "off"       # off, v1, v2 or v1_v2: accepted PROXY headers from trusted proxies
trusted_proxies = []         # CIDRs the proxy connects from; required when either feature is on
allow_unrestricted_trusted_proxies = false # allows 0.0.0.0/0 or ::/0 (dangerous)
velocity_forwarding = false  # true: require a verified Velocity modern-forwarding answer at login
forwarding_secret_file = "forwarding.secret" # 0600 regular file, at most 4096 bytes
```

Every switch is off by default. `proxy_protocol = "off"` and `velocity_forwarding = false` mean the engine never
reads a PROXY header and never asks for a forwarding query. Turning either feature on without at least one CIDR in
`trusted_proxies` is refused at startup. A CIDR that covers every address (`0.0.0.0/0`, `::/0` or the IPv4-mapped
`::ffff:0.0.0.0/96`) is also refused unless `allow_unrestricted_trusted_proxies = true` is set explicitly, and the
startup output warns when it is. Requiring Velocity forwarding with `server.online_mode = true` is refused: the
proxy authenticates the account, so the backend must not check it again.

With `proxy_protocol` set, only trusted peer addresses may send a header; an untrusted connection is closed before
any bytes are read and takes no connection slot. v1 headers are limited to 108 bytes, v2 headers to 4096 bytes, TLV
lengths are bounded, a duplicate or bad CRC32C TLV is rejected, and a trusted connection that does not finish its
header within five seconds is closed. At most 64 trusted connections may wait for a header at once, and those waits
are provisional (the server can reclaim the slot when it is full). Anything after the header is preserved for the
Minecraft protocol.

With `velocity_forwarding` set, the trusted proxy connection receives one login query on the
`velocity:player_info` channel (asking for version 4) and the login is accepted only after the answer's HMAC-SHA256
verifies and its fields pass strict checks. Versions 1 through 4 from Velocity 3.4+ are accepted; version 0 and
future versions are refused as unsupported. The signed body must contain a valid non-null UUID, a valid player
name, a valid address, bounded properties and no trailing bytes. A wrong or duplicate transaction id, a short or
tampered HMAC, an unexpected packet, a missing answer, a timeout, an untrusted direct peer, or an invalid field all
fail closed with the unverified-username disconnect; the server never falls back to offline UUIDs. When both
PROXY protocol and Velocity forwarding are on, the address in the PROXY header must equal the signed address in
the Velocity answer or the login is refused.

## `forwarding.secret` hygiene

The forwarding secret file must contain the exact same bytes that Velocity's `forwarding.secret` contains
(trailing `\r`/`\n` is stripped). Sunrise refuses to start if the file is missing, empty, larger than 4096 bytes,
not a regular file, a symlink, a hard link, or (on Unix) does not have mode `0600`. Error messages name only the
path; the secret bytes are never logged or included in a formatted value.

Create it with owner-only permissions:

```sh
install -m 600 /dev/null forwarding.secret
# copy or generate the secret, then verify:
stat -c '%a %F %n' forwarding.secret   # 600 regular file
```

A leftover `forwarding.secret` in the server folder while `proxy.velocity_forwarding = false` stops the start and
says what to do: delete it or enable Velocity forwarding. Do not commit `forwarding.secret` to version control and
do not leave it readable by other users.

### Zero-downtime secret rotation

Sunrise reads the secret when the engine starts and does not hot-reload it; Velocity also requires the matching
secret. There is no mixed-key window in which one proxy can sign for backends on both secrets, so rotate the whole
network as one coordinated change rather than editing one backend at a time.

1. Generate a new secret (`head -c 32 /dev/urandom | base64` or Velocity's generator) and write it to a staging
   file with mode `0600` on every backend and on the Velocity proxy.
2. On a multi-server network, use `[transfer]` to move players off one backend at a time so each backend can be
   restarted with the new secret without interrupting the players already on other backends. New logins stay
   paused only during the proxy cutover; existing sessions that were already authenticated stay connected until
   their backend is drained.
3. Atomically replace `forwarding.secret` with the staged file (`mv` after `chmod 600`, or `install -m 600`) on
   every host at the cutover, restart/reload Velocity so it reads the new secret, and finally reopen logins.
4. Verify the permissions (`600`) and that a fresh login through the proxy succeeds on every backend. Keep a copy
   of the old secret only until the rotation is verified, then destroy it.

Deleting or truncating a running backend's secret file does not change its loaded key, but it will stop the next
start; stage the new file first, never leave an empty file in place.

## Velocity 3.4+ setup

1. Run Velocity 3.4 or newer on its own port and set modern forwarding in `velocity.toml`:

   ```toml
   player-info-forwarding-mode = "modern"
   ```

2. Put the same `forwarding.secret` (mode `600`) in Velocity's folder and in every Sunrise server folder.
3. In each Sunrise `server.toml`, set `[server] online_mode = false`, and enable forwarding with the proxy's
   address or range:

   ```toml
   [server]
   online_mode = false
   whitelist = false

   [proxy]
   trusted_proxies = ["127.0.0.1/32", "10.0.0.0/8"]
   velocity_forwarding = true
   forwarding_secret_file = "forwarding.secret"
   ```

   Use only the addresses Velocity actually connects from; loopback and the private/VPN network between proxy
   and backends are typical. If you also enable HAProxy PROXY protocol from Velocity or an external load balancer,
   set `proxy_protocol = "v1_v2"` (or the exact version) and keep `trusted_proxies` to those peers. Leave
   `proxy_protocol = "off"` when Velocity is not configured to send PROXY headers.
4. Point Velocity's `[servers]` entries at each Sunrise backend. Players connect only to Velocity; do not expose
   the backend ports to the internet.
5. Install **Geyser-Velocity** and **ViaVersion** on the Velocity proxy, not on the Sunrise backend. Geyser
   translates Bedrock clients, and ViaVersion lets supported older/newer Java clients connect to the proxy; the
   backend only needs to speak the pinned Minecraft Java protocol and receives the proxy-authenticated profile and
   canonical client address.
6. For multi-server hand-overs between Sunrise backends, enable `[transfer]` in each backend's `server.toml` as
   described in [server.md](server.md). It requires all of the conditions above (Velocity forwarding with a valid
   secret, at least one trusted proxy CIDR, offline mode, and the fail-closed login gate).

Check `GET /api/v1/status` on a running server: `proxy_protocol`, `velocity_forwarding` and
`trusted_proxies_count` report the active mode without exposing the secret, file path or proxy addresses. Player
and event responses expose the canonical `client_ip` separately from `proxy_peer` when a request is proxied.

## Clean-room provenance

The PROXY protocol decoder and Velocity modern-forwarding implementation in Sunrise were written from public
protocol specifications (HAProxy PROXY protocol v1/v2 and Velocity's documented modern-forwarding login plugin
format) and from the test proxy in [`tools/server_transfer_e2e.py`](../tools/server_transfer_e2e.py). No GPL
Velocity source code was read, copied or translated for this implementation. The golden wire vectors in the tests
were built from that public format and checked against the protocol's field layout.
