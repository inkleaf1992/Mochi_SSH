#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![allow(non_snake_case)]

mod app;
mod backend;
mod dialogs;
mod panels;
mod terminal;
mod theme;

use mochi_ssh_core::mcp::McpServer;
use mochi_ssh_core::{data_directory, Store};
use std::sync::{Arc, Mutex};

/// `Mochi_SSH --mcp`：以 stdio MCP 服务器运行，stdout 只输出 JSON-RPC，日志写 stderr。
fn run_mcp() -> i32 {
    let result = (|| -> anyhow::Result<McpServer> {
        let directory = data_directory()?;
        let store = Store::open(&directory)?;
        Ok(McpServer::new(Arc::new(Mutex::new(store))))
    })();
    match result {
        Ok(mut server) => server.run_stdio(),
        Err(error) => {
            eprintln!("[mochi-mcp] 启动失败：{error:#}");
            1
        }
    }
}

fn main() -> eframe::Result<()> {
    if std::env::args().skip(1).any(|argument| argument == "--mcp") {
        std::process::exit(run_mcp());
    }
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([1440.0, 920.0])
            .with_min_inner_size([1020.0, 680.0])
            .with_title("Mochi_SSH"),
        ..Default::default()
    };
    eframe::run_native(
        "Mochi_SSH",
        options,
        Box::new(|cc| Ok(Box::new(app::MochiApp::new(cc)))),
    )
}
