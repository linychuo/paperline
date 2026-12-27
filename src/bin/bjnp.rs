// SPDX-License-Identifier: GPL-2.0-or-later

//! Small command line front-end for the `bjnp` library.

use std::process::exit;
use std::time::Duration;

use paperline::bjnp::client::{discover, get_id, get_status, resolve, PrintSession};

fn usage() {
    eprintln!(
        "Usage:\n  \
         bjnp discover                列出局域网内的 Canon 打印机\n  \
         bjnp id <host>               查询 IEEE-1284 标识\n  \
         bjnp status <host>           查询状态\n  \
         bjnp print <host> <file>     打印文件（Canon 光栅/BJL 数据）"
    );
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        usage();
        exit(2);
    }
    let r = match args[0].as_str() {
        "discover" => cmd_discover(),
        "id" if args.len() >= 2 => cmd_id(&args[1]),
        "status" if args.len() >= 2 => cmd_status(&args[1]),
        "print" if args.len() >= 3 => cmd_print(&args[1], &args[2]),
        _ => {
            usage();
            exit(2);
        }
    };
    if let Err(e) = r {
        eprintln!("error: {e}");
        exit(1);
    }
}

fn cmd_discover() -> paperline::bjnp::Result<()> {
    for p in discover(Duration::from_secs(3))? {
        println!(
            "{}\t{}\t{}",
            p.addr,
            p.model,
            p.ieee1284_id.replace(';', " ").trim()
        );
    }
    Ok(())
}

fn cmd_id(host: &str) -> paperline::bjnp::Result<()> {
    let (model, id) = get_id(resolve(host)?)?;
    println!("model: {model}");
    println!("id:    {id}");
    Ok(())
}

fn cmd_status(host: &str) -> paperline::bjnp::Result<()> {
    let s = get_status(resolve(host)?)?;
    println!("{s}");
    Ok(())
}

fn cmd_print(host: &str, file: &str) -> paperline::bjnp::Result<()> {
    let addr = resolve(host)?;
    let data = std::fs::read(file)?;
    let title = std::path::Path::new(file)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("job");
    let mut session = PrintSession::start(addr, "rust-bjnp", title)?;
    session.send(&data)?;
    session.finish()?;
    println!("printed {} bytes to {addr}", data.len());
    Ok(())
}
