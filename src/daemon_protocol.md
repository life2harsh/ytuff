# Daemon IPC protocol (v2)

The TUI, the tray and every CLI command talk to the background daemon over a local,
per-user connection. Code: transport in `ipc.rs`, protocol and server in `daemon.rs`,
TUI client in `attach.rs`.

## Endpoint and access

| OS | Endpoint | Who can connect |
|---|---|---|
| Linux | `$XDG_RUNTIME_DIR/ytuff/daemon.sock` (or `/tmp/ytuff-<uid>/daemon.sock` without `XDG_RUNTIME_DIR`) | Socket mode `0600`, directory `0700` and owned by the user (a directory someone else created is refused). The daemon also checks the peer's uid (`SO_PEERCRED`). |
| macOS / BSD | `$TMPDIR/ytuff/daemon.sock` | Same file modes; `$TMPDIR` is already per user. |
| Windows | `\\.\pipe\ytuff-daemon-<user SID>` | Owned by the user, DACL `D:P(A;;GA;;;<user SID>)`: only that user, no read access for Everyone. Remote clients are rejected. |

The client checks the other end too, before it reads the token or sends anything: the
daemon's uid on Linux, the pipe's owner on Windows. The names above are predictable, so
another user could be listening there first.

Each user gets their own daemon, and only one: it holds a lock on `daemon.lock` (next to the
token) from before it touches the socket until after it has removed it. There is no TCP port any more; `daemon_addr` in old
configs is ignored, and `ensure_daemon` asks a pre-v2 daemon on `127.0.0.1:38185` to quit
so two daemons don't play at once.

On start, before listening, the daemon writes a random 256-bit token (hex) next to the socket
(`daemon.token`, mode `0600`), or to `%LOCALAPPDATA%\ytuff\daemon.token` on Windows, and
deletes it on shutdown, before the socket.

## Framing

UTF-8 JSON, one object per line (`\n`), at most 16 MiB per line.

### Handshake

The client's first line:

```json
{"version":2,"token":"<contents of daemon.token>"}
```

The daemon answers `{"ok":true,"version":2,"message":"welcome"}`, or `"ok":false` with a
reason (`bad token`, unsupported version), and then closes the connection.

### Requests and responses

```json
{"id":1,"request":{"kind":"next"}}
{"id":2,"request":{"kind":"skip_forward","secs":10}}
{"id":3,"request":{"kind":"play_track","track":{ ...Track... }}}
```

`request` is an `RpcRequest` (see `daemon.rs`), tagged by `kind` in snake_case. Every
request gets exactly one response with the same `id`:

```json
{"type":"response","id":1,"response":{"ok":true,"message":"next","status":null,"lyrics":null}}
```

`status` (the full `PlayerStatus`) is only filled in for `status` requests, and `lyrics` for
`lyrics` requests. A connection may send any number of requests; responses come back in
order, but events can arrive between them.

### Subscribe and events

After `{"id":4,"request":{"kind":"subscribe"}}` the connection also receives events,
starting with a snapshot of the whole state:

```json
{"type":"event","event":{"event":"snapshot","status":{ ...PlayerStatus... }}}
```

After that only changes are sent:

| `event` | Fields | Sent when |
|---|---|---|
| `track` | `current` (Track or null) | the current track changes |
| `position` | `position_secs`, `duration_secs`, `is_playing` | about once a second while playing, and on pause/resume/seek |
| `queue` | `ids` (new order), `added` (full tracks for ids the subscriber hasn't seen as queued or current) | the queue changes |
| `settings` | `settings`: `autoplay`, `repeat_mode`, `shuffle_on`, `volume`, `sleep_remaining_secs`, `lyrics_cached` | any of these change |
| `devices` | `devices` (`[name, is_current]` pairs) | the output device list changes |
| `message` | `text` (string or null) | the playback message changes |

The daemon compares its own state after each request and every 40 ms, and only writes when something changed, so
an idle subscriber costs no traffic and the daemon sees no requests from it. A client that
gets a `queue` id it can't resolve should send one `status` request and rebuild from that.

### One-shot use (CLI)

CLI commands connect (starting the daemon if nothing is listening), do the handshake, send a
single request with `id` 1, read frames
until the matching response, and disconnect. The whole exchange is bounded by 30 s.

## Edge cases

- **Several clients:** any number can subscribe at once; each gets its own snapshot.
- **Slow client:** every connection has its own writer thread and queue, so a stalled client
  never holds up the daemon or other clients. Its queue isn't bounded; it catches up when it
  reads again.
- **Client disconnects:** its subscription is removed.
- **Daemon crash:** the OS drops its lock, and the next daemon replaces the leftover socket
  and token. If several start at once, only the one that gets the lock does.
- **Not running** means that connecting failed because nothing listens. If a daemon refuses
  the client or its token can't be read, `status`, `shutdown` and the rest report that error.

## Diagnostics

Two hidden commands help when debugging:

- `ytuff daemon-stats` prints counters: `connections`, `requests`, `status_requests`,
  `events_sent`, `subscribers`. With only the TUI open and idle, `status_requests` stays put.
- `ytuff daemon-events` subscribes and prints every event as a JSON line.
