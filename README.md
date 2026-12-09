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
  that holds the files. It serves Surfer's WASM web build over HTTP on `127.0.0.1`
  and, when a waveform file is opened, asks Zed (LSP `window/showDocument`, external)
  to open the viewer URL in your browser.

Because the server runs wherever the files live, this also works for SSH and WSL
remote projects.

## Features

- VCD language registration (plain text) so Zed recognises `.vcd` files.
- Automatically opens the file in Surfer (in your browser) when a waveform file is opened.
- Bundled Surfer web build, no internet access needed at runtime.
- Works for remote projects (SSH, WSL2) via port forwarding.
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
| `port`        | `8910`      | HTTP port on 127.0.0.1 the server listens on. |
| `viewer`      | `"browser"` | `"browser"` opens the bundled web build in your browser; `"native"` launches a native `surfer` binary. |
| `surfer_path` | `null`      | Path to the native `surfer` binary for `viewer = "native"`; otherwise it is searched on `PATH`. |
| `binary.path` | unset       | Use this server binary instead of the downloaded one. |

## Remote development

The server runs on the remote host, so the HTTP port must be reachable from your
local browser.

- **SSH**: add a port forward to your Zed settings:
  ```json
  {
    "ssh_connections": [
      {
        "host": "my-server",
        "port_forwards": [{ "local_port": 8910, "remote_port": 8910 }]
      }
    ]
  }
  ```
  Use the same number as the `port` setting.
- **WSL2**: works through WSL's localhost forwarding, no extra setup needed.
- **Native viewer mode** (`viewer = "native"`) is only meaningful for local projects,
  since it opens a window on the machine running the server.

## Binary formats (.fst / .ghw)

`.fst` and `.ghw` are binary, so Zed will not open them as editor buffers and no
language server is triggered. Instead:

- open any `.vcd` file and use the code action **"Surfer: list waveform files in workspace"**,
  which opens an index page with links to all waveform files, or
- open `http://localhost:8910/<token>/` in your browser; the exact URL is printed in
  Zed's LSP log (`zed: open log`).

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
