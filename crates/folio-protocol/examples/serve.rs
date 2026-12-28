//! 最小可运行的 WebDAV 服务器示例（供 rclone / Windows 资源管理器 / macOS Finder 手动验收）。
//!
//! 运行：
//! ```bash
//! cargo run -p folio-protocol --example serve -- ./folio-data 127.0.0.1:4918
//! ```
//! 然后用客户端挂载 `http://127.0.0.1:4918/`（WebDAV）。

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;

use dav_server::DavHandler;
use folio_domain::{BlockStore, MetadataStore};
use folio_protocol::{FolioFs, SqliteLockSystem};
use folio_store::{FsBlockStore, SqliteMetadataStore};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "./folio-data".to_string());
    let addr: SocketAddr = std::env::args()
        .nth(2)
        .unwrap_or_else(|| "127.0.0.1:4918".to_string())
        .parse()?;

    tokio::fs::create_dir_all(format!("{root}/blocks")).await?;
    let blocks = Arc::new(FsBlockStore::new(format!("{root}/blocks"))?);
    let meta = Arc::new(SqliteMetadataStore::open(format!("{root}/meta.sqlite")).await?);
    let lock = SqliteLockSystem::open(format!("{root}/locks.sqlite")).await?;

    let fs = FolioFs::new(
        blocks as Arc<dyn BlockStore>,
        meta as Arc<dyn MetadataStore>,
    );
    let dav = DavHandler::builder()
        .filesystem(Box::new(fs))
        .locksystem(Box::new(lock))
        .build_handler();

    let listener = TcpListener::bind(addr).await?;
    println!("folio WebDAV listening on http://{addr}/  (root={root})");
    loop {
        let (stream, _) = listener.accept().await?;
        let dav = dav.clone();
        let io = TokioIo::new(stream);
        tokio::task::spawn(async move {
            let _ = http1::Builder::new()
                .serve_connection(
                    io,
                    service_fn(move |req| {
                        let dav = dav.clone();
                        async move { Ok::<_, Infallible>(dav.handle(req).await) }
                    }),
                )
                .await;
        });
    }
}
