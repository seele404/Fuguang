//! 本地只读 MCP stdio 入口：仅在传入 --mcp --scope <id> 时运行。
//! 不创建 GPU 窗口、托盘或全局热键，不把笔记正文、令牌或路径写入日志。

use anyhow::{ensure, Result};
use fuguang_core::{mcp::McpSession, now, Db};
use std::{
    env,
    io::{self, BufRead, Write},
    path::PathBuf,
};

pub fn run() -> Result<()> {
    let mut args = env::args().skip(1);
    let mut scope_id: Option<String> = None;
    let mut data_dir: Option<PathBuf> = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--scope" => scope_id = args.next(),
            "--data-dir" => data_dir = args.next().map(PathBuf::from),
            _ => {}
        }
    }

    let scope_id = scope_id
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("missing --scope"))?;
    let root = data_dir.unwrap_or_else(|| {
        PathBuf::from(env::var_os("LOCALAPPDATA").unwrap_or_else(|| ".".into())).join("Fuguang")
    });
    let db_path = root.join("notes.sqlite");
    ensure!(db_path.is_file(), "database unavailable");

    let db = Db::open(db_path)?;
    let mut session = McpSession::new(scope_id);

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if let Some(resp) = session.handle_jsonrpc(&db, &line, now()) {
            writeln!(out, "{resp}")?;
            out.flush()?;
        }
    }
    Ok(())
}
