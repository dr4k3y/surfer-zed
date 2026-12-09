# Surfer Waveform Viewer for Zed

Open `.vcd` (and `.fst` / `.ghw`) waveform files in the
[Surfer](https://gitlab.com/surfer-project/surfer) waveform viewer, straight from
[Zed](https://zed.dev).

## Why a browser tab?

Zed extensions cannot render custom views: there is no extension webview API
(see [zed-industries/zed#21208](https://github.com/zed-industries/zed/issues/21208)).
So this project consists of two parts:

- a Zed extension that registers a "language server" for `.vcd` files, and
- a companion native binary, `surfer-zed-server`, which Zed launches on the machine
  that holds the files. It serves Surfer's WASM web build over HTTP (on `127.0.0.1`,
  and in SSH sessions also directly on the host's network address) and, when a
  waveform file is opened, asks Zed (LSP `window/showDocument`, external) to open
  the viewer URL in your browser.

Because the server runs wherever the files live, this also works for SSH and WSL
remote projects.

## Features

- VCD language registration (plain text) so Zed recognises `.vcd` files.
- Automatically opens the file in Surfer (in your browser) when a waveform file is opened.
- One viewer tab: files opened later load into the already open Surfer tab instead of
  spawning a new tab each time.
- Large files are parsed on the machine that holds them (embedded Surfer server, "surver")
  and only the signals you look at are sent to the browser.
- Ctrl/Cmd+click on the first line of a `.vcd` opens it in Surfer.
- Bundled Surfer web build, no internet access needed at runtime.
- Works for remote projects out of the box: SSH (direct access, or port forwarding) and WSL2.
- Optional native viewer mode: launch a locally installed `surfer` binary instead.
- Code action "Surfer: list waveform files in workspace" opens an index page of all waveform files.

## Installation

### Development extension

1. Install Rust via [rustup](https://rustup.rs) and add the target Zed needs:
   `rustup target add wasm32-wasip2`.
2. Build the companion server:
   ```sh
   scripts/build-surfer-wasm.sh        # needs trunk: cargo install trunk --locked
   cargo build --release --manifest-path server/Cargo.toml
   ```
   (Without the first step the server still builds but serves a page saying the
   assets were not built.)
3. In Zed run `zed: install dev extension` and select this repository.
4. Point Zed at the server binary in `settings.json`:
   ```json
   {
     "lsp": {
       "surfer-zed": {
         "binary": { "path": "/path/to/surfer-zed/server/target/release/surfer-zed-server" }
       }
     }
   }
   ```

### From releases

Once published, the extension downloads the matching `surfer-zed-server` binary from
the GitHub releases of this repository automatically. Supported platforms: macOS
(aarch64, x86_64), Linux (x86_64, aarch64, musl static) and Windows (x86_64).

## Settings

```json
{
  "lsp": {
    "surfer-zed": {
      "binary": { "path": "/optional/override/surfer-zed-server", "arguments": [] },
      "initialization_options": {
        "auto_open": true,
        "port": 8910,
        "remote_access": "direct",
        "viewer": "browser",
        "surfer_path": null,
        "surver": "auto",
        "surver_threshold_mb": 20
      }
    }
  }
}
```

| Option        | Default     | Meaning |
|---------------|-------------|---------|
| `auto_open`   | `true`      | Open the viewer automatically when a waveform file is opened in Zed. |
| `port`        | per environment | HTTP port the server listens on. Default: `8910` for local sessions, `8911` for WSL and SSH sessions (so a local and a remote session never compete for the same port on your machine). An explicit value always wins; `null` restores the default. |
| `remote_access` | `"direct"` | Only relevant in SSH sessions. `"direct"`: besides 127.0.0.1 the server also listens on the address the SSH client used to reach the host, and viewer URLs point there, so no port forwarding is needed. `"forward"`: listen on 127.0.0.1 only and use Zed `port_forwards`. |
| `viewer`      | `"browser"` | `"browser"` opens the bundled web build in your browser; `"native"` launches a native `surfer` binary. |
| `surfer_path` | `null`      | Path to the native `surfer` binary for `viewer = "native"`; otherwise it is searched on `PATH`. |
| `surver`      | `"auto"`    | How files are served to the viewer. `"auto"`: files of at least `surver_threshold_mb` are parsed server side by the embedded surver; smaller files are downloaded and parsed in the browser. `"always"`: every file goes through surver. `"never"`: always download the whole file. If surver cannot start, the plain download is used. |
| `surver_threshold_mb` | `20` | Size limit (MiB) for `surver = "auto"`. `null` restores the default. |
| `binary.path` | unset       | Use this server binary instead of the downloaded one. |

## One viewer tab

The first file you open creates a Surfer tab in your browser. While that tab is
open, every further waveform file you open in Zed is loaded into it (Surfer replaces
the current waveform), and the tab title changes to `<file> - Surfer`; a leading
`●` marks a load that happened while the tab was in the background. A browser
cannot be raised from the server side, so switch to the tab yourself.

- A tab counts as open while it keeps polling the server (it is considered gone about
  35 seconds after it stopped, for example when the browser discarded it); the next
  file then opens a fresh tab.
- If you open the viewer in a second tab (for example with the link below), the older
  tab steps aside: it tries to close itself and otherwise shows a notice with a
  "Use this tab again" button.

### Opening a file with Ctrl/Cmd+click

Every `.vcd` document has a link over its first line (tooltip "Open in Surfer").
Ctrl+click (Cmd+click on macOS) on the first line opens the file in the viewer. This
relies on Zed's LSP document links (`lsp_document_links`, enabled by default). The
alternative is `ctrl+.` / `cmd+.` and **Open in Surfer**.

## Large files (surver)

The server embeds Surfer's own remote server, surver (same project and release tag as
the web build). For files above `surver_threshold_mb` (default 20 MiB) the browser
does not download the whole file; surver parses it on the machine that holds the
file, using several threads, and the browser requests only the signals you add to the
view. Requests go through the same HTTP port and token as the viewer
(`/<token>/surver/<id>/...`), so no extra port has to be reachable, locally or over
SSH. Idle surver instances are stopped after 30 minutes and started again on demand.

## Remote development

The server runs on the machine that holds the files, so the viewer's HTTP port must
be reachable from the browser on your local machine. The server detects where it
runs and chooses sensible defaults (an explicit `port` always wins):

| Environment | Detection | Port | Listens on | Viewer URL |
|-------------|-----------|------|------------|------------|
| Local | none of the below | 8910 | 127.0.0.1 | `http://localhost:8910/...` |
| WSL2 | `WSL_DISTRO_NAME` set | 8911 | 127.0.0.1 | `http://localhost:8911/...` |
| SSH, `remote_access: "direct"` (default) | `SSH_CONNECTION` | 8911 | 127.0.0.1 and the server address of the SSH connection | `http://<server address>:8911/...` |
| SSH, `remote_access: "forward"` (or server address unknown) | `SSH_CONNECTION` / `SSH_CLIENT` | 8911 | 127.0.0.1 | `http://localhost:8911/...` |

At startup the server logs what it detected and where it listens (Zed's LSP log,
`zed: open log`).

### SSH

- **Direct access (default)** works out of the box when your local machine can
  reach the remote host on its SSH address (LAN, VPN, Tailscale, ...). The server
  also listens on the address the SSH client connected to, and the browser is
  opened on `http://<that address>:8911/<token>/...`. Notes:
  - The connection is plain HTTP, protected only by the random token in the URL.
    Use it on networks you trust.
  - The firewall of the remote host must allow incoming connections to port 8911.
  - 127.0.0.1:8911 is served too, so a Zed `port_forwards` entry keeps working as
    a fallback. If the server cannot bind the SSH address it falls back to
    localhost only and shows a warning.
- **Forward mode** is for NAT, jump hosts, or when the firewall cannot be opened.
  Set `remote_access` to `"forward"` and add a port forward:
  ```json
  {
    "lsp": {
      "surfer-zed": { "initialization_options": { "remote_access": "forward" } }
    },
    "ssh_connections": [
      {
        "host": "my-server",
        "port_forwards": [{ "local_port": 8911, "remote_port": 8911 }]
      }
    ]
  }
  ```
  If you changed `port`, use that number instead of 8911.

### WSL2

Works automatically through WSL's localhost forwarding; no extra setup needed.

### Native viewer

`viewer = "native"` is only meaningful for local projects, since it opens a window
on the machine running the server.

## Binary formats (.fst / .ghw)

`.fst` and `.ghw` are binary, so Zed will not open them as editor buffers and no
language server is triggered. Instead:

- open any `.vcd` file and use the code action **"Surfer: list waveform files in workspace"**,
  which opens an index page with links to all waveform files, or
- open `http://localhost:8910/<token>/` in your browser (the port and host depend on
  your environment, see above); the exact URL is printed in
  Zed's LSP log (`zed: open log`).

## Troubleshooting

- **404 page in the browser ("Unknown link").** A different surfer-zed server than
  the one that created the link answered. Typical cause: a local Zed window and a
  remote session use the same port, so the SSH port forward of the remote session
  could not bind it (the port is taken locally) and the browser reached the local
  server instead. Local sessions use port 8910 and remote sessions 8911 by default,
  and SSH sessions use direct access by default, which avoids the problem. If you
  set `port` explicitly, make sure different sessions use different ports.
- **The viewer does not reopen when I click an already open file in the project
  panel.** This cannot be detected: when a tab is merely focused, Zed sends nothing to
  language servers (only opening a buffer produces an event). Ctrl+click (Cmd+click on
  macOS) on the first line of the file, or press `ctrl+.` (`cmd+.`) and choose
  **Open in Surfer** (offered anywhere in a waveform file), or close the tab and open
  it again. (Reopening the same file within 3 seconds is ignored to suppress duplicate
  events.)
- **Ctrl/Cmd+click on the first line does nothing.** Check that
  `lsp_document_links` is not disabled in your Zed settings, and that the file is a
  `.vcd` document opened in an editor tab.
- **The browser cannot connect in an SSH session.** With direct access the firewall
  on the remote host must allow the port (8911 by default), and your machine must be
  able to reach the host at the address you used for SSH. Otherwise set
  `remote_access` to `"forward"` and add the `port_forwards` entry described above.

## Limitations

- VCD files are text, so Zed still opens them in an editor tab (large ones can be slow).
- Without surver (`surver = "never"`, or files below the threshold) Surfer runs as WASM
  in the browser and parses the file single-threaded.
- The browser tab cannot be brought to the foreground by the server; look for the `●`
  marker in the tab title.

## Development

```sh
scripts/build-surfer-wasm.sh                              # builds server/assets/surfer/ (SURFER_REF, default v0.7.0)
cargo build --release --manifest-path server/Cargo.toml   # companion server
cargo build --release --target wasm32-wasip2              # the Zed extension
```

`scripts/build-surfer-wasm.sh --download` fetches the upstream CI web artifact
(main branch, unpinned) instead of building.

### Releasing

1. Bump the version in `extension.toml`, `Cargo.toml` and `server/Cargo.toml`
   (releases are downloaded from `dr4k3y/surfer-zed`, see `GITHUB_REPO` in `src/lib.rs`).
2. Tag and push: `git tag vX.Y.Z && git push origin vX.Y.Z`.
   The `Release` workflow builds the Surfer web assets, builds the server for all
   five targets and attaches `surfer-zed-server-<target>.tar.gz` / `.zip` to the
   GitHub release.

## Credits & license

- [Surfer](https://gitlab.com/surfer-project/surfer) by the Surfer contributors, EUPL-1.2
  (the web build and the embedded surver, both from the same release tag).
- This project is licensed under the [EUPL-1.2](LICENSE); see [NOTICE](NOTICE) for the bundled Surfer build.
