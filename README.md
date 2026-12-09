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
        "surfer_path": null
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
| `binary.path` | unset       | Use this server binary instead of the downloaded one. |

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
- **The viewer does not reopen when I click an already open file.** Zed only tells
  the server when a buffer is opened, not when you switch to an existing tab. Press
  `ctrl+.` (`cmd+.` on macOS) in the file and choose **Open in Surfer** (offered
  anywhere in a waveform file), or close the tab and open it again. (Reopening the
  same file within 3 seconds is ignored to suppress duplicate events.)
- **The browser cannot connect in an SSH session.** With direct access the firewall
  on the remote host must allow the port (8911 by default), and your machine must be
  able to reach the host at the address you used for SSH. Otherwise set
  `remote_access` to `"forward"` and add the `port_forwards` entry described above.

## Limitations

- VCD files are text, so Zed still opens them in an editor tab (large ones can be slow).
- Surfer runs as WASM in the browser and parses large files single-threaded.
- Each open creates a new browser tab.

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

- [Surfer](https://gitlab.com/surfer-project/surfer) by the Surfer contributors, EUPL-1.2.
- This project is licensed under the [EUPL-1.2](LICENSE); see [NOTICE](NOTICE) for the bundled Surfer build.
