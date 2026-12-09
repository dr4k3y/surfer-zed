//! `surfer-zed-server`: companion language server for the Surfer Zed extension.
//!
//! It speaks LSP over stdio (logging goes to stderr only), serves Surfer's
//! WASM web build on 127.0.0.1 and asks Zed to open the viewer URL in the
//! browser when a waveform file (.vcd/.fst/.ghw) is opened.

mod config;
mod env;
mod http;
mod instance;
mod lsp;
mod open;
mod registry;
mod surver;
mod viewer;

fn main() {
    let mut args = std::env::args().skip(1);
    if let Some(arg) = args.next() {
        match arg.as_str() {
            "--version" | "-V" => {
                println!("surfer-zed-server {}", http::VERSION);
                return;
            }
            "--help" | "-h" => {
                println!(
                    "surfer-zed-server {}\n\nUsage: surfer-zed-server [--stdio | --version | --help]\n\n\
                     Runs a language server on stdio that opens waveform files in the Surfer viewer.",
                    http::VERSION
                );
                return;
            }
            "--stdio" => {}
            other => eprintln!("[surfer-zed] ignoring unknown argument {other:?}"),
        }
    }

    match lsp::run() {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("[surfer-zed] fatal: {e}");
            std::process::exit(1);
        }
    }
}
