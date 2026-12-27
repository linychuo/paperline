// SPDX-License-Identifier: GPL-2.0-or-later

//! paperline —— 用 Rust 自研的轻量打印服务器。
//!
//! - `server` / `cli` / `config` / `filter` / `backend` / `jobs` / `store` …
//!   精简打印服务骨架：读配置 → IPP/AirPrint → 过滤管线 → 后端 → spool → 异步队列。
//! - `bjnp`：Canon BJNP 网络打印协议（参考 `cups-bjnp` 实现），含 mock 打印机。
//!
//! 可执行程序：
//! - `paperline`（`src/main.rs`）：打印服务器 + 客户端 CLI。
//! - `bjnp`（`src/bin/bjnp.rs`）：BJNP 探测/打印小工具。

pub mod backend;
pub mod bjnp;
pub mod canon;
pub mod cli;
pub mod config;
pub mod dnssd;
pub mod filter;
pub mod ipp;
pub mod jobs;
pub mod mdns;
pub mod mime;
pub mod prefs;
pub mod security;
pub mod server;
pub mod store;
pub mod tls;
pub mod tomlconf;
pub mod util;
pub mod web;

use std::path::PathBuf;

pub fn usage() {
    eprintln!(
        "用法:\n  \
         paperline --version\n  \
         paperline serve [--config DIR]\n  \
         paperline check-config [--config DIR]\n  \
         paperline status [--server HOST:PORT]\n  \
         paperline list-printers [--server HOST:PORT]\n  \
         paperline jobs [--completed] [--server HOST:PORT]\n  \
         paperline cancel JOB_ID [--server HOST:PORT]\n  \
         paperline print FILE --printer NAME [--title T] [--copies N]\n  \
         --color-mode auto|color|monochrome  --media iso_a4_210x297mm|na_letter_8.5x11in\n  \
         --media-type stationery|photographic-glossy|luster|semigloss\n  \
         --sides one-sided|two-sided-long-edge|two-sided-short-edge [--server HOST:PORT]"
    );
}

const CLI_COMMANDS: [&str; 5] = ["status", "list-printers", "jobs", "cancel", "print"];
const SERVER_COMMANDS: [&str; 3] = ["serve", "check-config", "help"];

/// 需要消费下一个参数的选项。识别子命令时必须跳过这些值，否则
/// `--printer jobs print x` 里的 `jobs` 会被误当成子命令。
const VALUE_FLAGS: [&str; 19] = [
    "--server",
    "-s",
    "--printer",
    "-p",
    "--title",
    "--format",
    "--copies",
    "-n",
    "--color-mode",
    "--media",
    "--media-type",
    "--sides",
    "--user",
    "-U",
    "--password",
    "-P",
    "--ca",
    "--config",
    "-c",
];

/// 找到子命令的位置：跳过选项及其值，遇到位置参数（文件名等）即停止，
/// 避免文件名恰好叫 `print` / `jobs` 时误判。
fn find_command(raw: &[String], known: &[&str]) -> Option<usize> {
    let mut i = 0usize;
    while i < raw.len() {
        let a = raw[i].as_str();
        if a == "--help" || a == "-h" || a == "--version" || a == "-V" {
            return Some(i);
        }
        if a.starts_with('-') {
            i += if VALUE_FLAGS.contains(&a) { 2 } else { 1 };
            continue;
        }
        if known.contains(&a) {
            return Some(i);
        }
        // 位置参数不是子命令 → 不再往后找。
        return None;
    }
    None
}

/// 程序入口（供 `src/main.rs` 调用）。
pub fn run() {
    let raw: Vec<String> = std::env::args().skip(1).collect();

    let known: Vec<&str> = SERVER_COMMANDS
        .iter()
        .chain(CLI_COMMANDS.iter())
        .copied()
        .collect();
    let cmd_pos = find_command(&raw, &known);
    let (cmd, rest): (String, Vec<String>) = match cmd_pos {
        Some(i) => {
            let c = raw[i].clone();
            let r: Vec<String> = raw
                .iter()
                .enumerate()
                .filter(|(j, _)| *j != i)
                .map(|(_, v)| v.clone())
                .collect();
            (c, r)
        }
        None => ("serve".to_string(), raw.clone()),
    };

    if cmd == "--help" || cmd == "-h" || cmd == "help" {
        usage();
        return;
    }

    if cmd == "--version" || cmd == "-V" {
        println!("paperline {}", env!("CARGO_PKG_VERSION"));
        return;
    }

    if CLI_COMMANDS.contains(&cmd.as_str()) {
        std::process::exit(cli::run(&raw));
    }

    // ---- 服务端命令：解析 --config ----
    let mut config_dir = PathBuf::from("/etc/paperline");
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--config" | "-c" => {
                i += 1;
                if i < rest.len() {
                    config_dir = PathBuf::from(&rest[i]);
                }
            }
            _ => {}
        }
        i += 1;
    }

    let mut cfg = match config::load(&config_dir) {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "paperline: cannot load config from {}: {e}",
                config_dir.display()
            );
            std::process::exit(1);
        }
    };

    if cfg.listen.is_empty() {
        cfg.listen.push("127.0.0.1:1631".into());
    }

    match cmd.as_str() {
        "check-config" => {
            println!("configuration OK");
            println!("  version: {}", env!("CARGO_PKG_VERSION"));
            println!("  listen:  {:?}", cfg.listen);
            println!("  spool:   {}", cfg.spool_dir.display());
            println!("  printers: {}", cfg.printers.len());
            for p in &cfg.printers {
                println!(
                    "    - {}  device={:?}  state={}  accepting={}",
                    p.name, p.device_uri, p.state, p.accepting
                );
            }
        }
        _ => {
            println!("paperline: config dir {}", config_dir.display());
            println!("paperline {} starting", env!("CARGO_PKG_VERSION"));
            for p in &cfg.printers {
                println!("  printer {} -> {:?}", p.name, p.device_uri);
            }
            let server = server::Server::new(cfg);
            if let Err(e) = server.run() {
                eprintln!("paperline: {e}");
                std::process::exit(1);
            }
        }
    }
}
