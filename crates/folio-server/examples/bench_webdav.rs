//! 轻量 WebDAV PUT 压测（keep-alive 持久连接，避免 curl-per-request 的进程/连接开销）。
//! 用法：bench_webdav <host:port> <threads> <reqs/thread> <body_size>
//! 例：bench_webdav 127.0.0.1:19280 100 20 4096

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::time::Instant;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let hp = a
        .get(1)
        .cloned()
        .unwrap_or_else(|| "127.0.0.1:19280".to_string());
    let threads: usize = a.get(2).and_then(|s| s.parse().ok()).unwrap_or(100);
    let reqs: usize = a.get(3).and_then(|s| s.parse().ok()).unwrap_or(20);
    let size: usize = a.get(4).and_then(|s| s.parse().ok()).unwrap_or(4096);
    let body = vec![b'x'; size];
    let all = Arc::new(Mutex::new(Vec::<u128>::new()));

    std::thread::scope(|s| {
        for t in 0..threads {
            let all = all.clone();
            let body = &body;
            let hp = &hp;
            s.spawn(move || {
                let stream = match TcpStream::connect(hp) {
                    Ok(s) => s,
                    Err(_) => return,
                };
                let mut wr = stream.try_clone().expect("clone");
                let mut rd = BufReader::new(stream);
                let mut lat = Vec::with_capacity(reqs);
                for i in 0..reqs {
                    let path = format!("/w/t{t}_{i}.bin");
                    let head = format!(
                        "PUT {path} HTTP/1.1\r\nHost: {hp}\r\nContent-Length: {size}\r\nConnection: keep-alive\r\n\r\n"
                    );
                    let t0 = Instant::now();
                    if wr.write_all(head.as_bytes()).is_err() || wr.write_all(body).is_err() {
                        break;
                    }
                    // 读状态行 + 头
                    let mut status = String::new();
                    if rd.read_line(&mut status).is_err() || status.is_empty() {
                        break;
                    }
                    let mut clen = 0usize;
                    loop {
                        let mut h = String::new();
                        if rd.read_line(&mut h).is_err() {
                            break;
                        }
                        if h == "\r\n" || h == "\n" || h.is_empty() {
                            break;
                        }
                        let lower = h.to_ascii_lowercase();
                        if let Some(v) = lower.strip_prefix("content-length:") {
                            clen = v.trim().parse().unwrap_or(0);
                        }
                    }
                    if clen > 0 {
                        let mut b = vec![0u8; clen];
                        let _ = rd.read_exact(&mut b);
                    }
                    lat.push(t0.elapsed().as_nanos());
                }
                if let Ok(mut g) = all.lock() {
                    g.extend(lat);
                }
            });
        }
    });

    let mut v = all.lock().map(|g| g.clone()).unwrap_or_default();
    if v.is_empty() {
        println!("no samples");
        return;
    }
    v.sort_unstable();
    let p = |q: f64| v[((q * v.len() as f64) as usize).min(v.len() - 1)] as f64 / 1e6;
    println!(
        "PUT size={size} threads={threads} n={} P50={:.1}ms P95={:.1}ms P99={:.1}ms max={:.1}ms",
        v.len(),
        p(0.5),
        p(0.95),
        p(0.99),
        v[v.len() - 1] as f64 / 1e6
    );
}
