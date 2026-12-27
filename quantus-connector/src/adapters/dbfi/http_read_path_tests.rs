//! Unit tests proving DBFI `post_read_object` pins an explicit read-only path allowlist
//! and rejects order/cancel/mutation paths with 0-HTTP on both mock and opted-in external hosts.
#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::{SocketAddr, TcpListener},
        sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            mpsc, Arc,
        },
        thread,
        time::Duration,
    };

    use qb_types::{time::Deadline, Secret};
    use serde_json::json;

    use crate::adapters::dbfi::{
        env::{is_allowed_dbfi_read_post_path, DBFI_PROD_BASE_URL, DBFI_READ_ONLY_POST_PATHS},
        http::DbfiTransport,
        order_wire::{DBFI_KR_CANCEL_PATH, DBFI_KR_ORDER_PATH, DBFI_US_ORDER_PATH},
        read::KR_QUOTE_PATH,
        types::DbfiConfig,
    };

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct CountingLoopback {
        addr: SocketAddr,
        stop: Arc<AtomicBool>,
        hits: Arc<AtomicUsize>,
        handle: thread::JoinHandle<Result<(), std::io::Error>>,
    }

    impl CountingLoopback {
        fn start(reply_body: &'static str) -> Result<Self, std::io::Error> {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            let addr = listener.local_addr()?;
            listener.set_nonblocking(true)?;
            let stop = Arc::new(AtomicBool::new(false));
            let hits = Arc::new(AtomicUsize::new(0));
            let stop_bg = Arc::clone(&stop);
            let hits_bg = Arc::clone(&hits);
            let handle = thread::spawn(move || -> Result<(), std::io::Error> {
                while !stop_bg.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            hits_bg.fetch_add(1, Ordering::AcqRel);
                            stream.set_read_timeout(Some(Duration::from_secs(2)))?;
                            let mut buf = [0u8; 2048];
                            drop(stream.read(&mut buf));
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply_body}",
                                reply_body.len()
                            );
                            drop(stream.write_all(resp.as_bytes()));
                            drop(stream.flush());
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            let (_tx, rx) = mpsc::channel::<()>();
                            let _ = rx.recv_timeout(Duration::from_millis(5));
                        }
                        Err(err) => return Err(err),
                    }
                }
                Ok(())
            });
            Ok(Self {
                addr,
                stop,
                hits,
                handle,
            })
        }

        fn hit_count(&self) -> usize {
            self.hits.load(Ordering::Acquire)
        }

        fn stop(self) -> TestResult {
            self.stop.store(true, Ordering::Release);
            self.handle.join().map_err(|_| "server panicked")??;
            Ok(())
        }
    }

    fn dbfi_cfg(url: &str, allow_external: bool) -> DbfiConfig {
        DbfiConfig::new(url)
            .with_access_token(Secret::new("synth-dbfi-read-guard-token".to_owned()))
            .with_approved_external_read_hosts(allow_external)
    }

    #[test]
    fn allowlist_contains_only_inquiry_paths_and_excludes_all_order_cancel_paths() {
        assert_eq!(DBFI_READ_ONLY_POST_PATHS.len(), 11);
        for path in DBFI_READ_ONLY_POST_PATHS {
            assert!(is_allowed_dbfi_read_post_path(path));
            assert!(
                path.contains("/inquiry/"),
                "read-only DBFI POST path must be under /inquiry/: {path}"
            );
            assert!(!path.ends_with("/order") && !path.contains("order-cancel"));
        }
        for forbidden in [
            DBFI_KR_ORDER_PATH,
            DBFI_KR_CANCEL_PATH,
            DBFI_US_ORDER_PATH,
            "/api/v1/trading/overseas-stock/order-cancel",
            "/oauth2/token",
            "/api/v1/trading/kr-stock/inquiry/balance?extra=1",
            "/api/v1/trading/kr-stock/inquiry/balance/../../order",
            "",
        ] {
            assert!(!is_allowed_dbfi_read_post_path(forbidden));
        }
    }

    #[test]
    fn post_read_object_rejects_order_and_cancel_paths_with_zero_http_on_loopback_and_external(
    ) -> TestResult {
        let server = CountingLoopback::start(r#"{"rsp_cd":"00000","rsp_msg":"OK","Out":{}}"#)?;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let deadline = Deadline::after(Duration::from_secs(3)).ok_or("deadline")?;
        let loopback_origin = format!("{}://{}", "http", server.addr);
        let local_transport = DbfiTransport::new_for_read_only(dbfi_cfg(&loopback_origin, false))?;
        let ext_transport = DbfiTransport::new_for_read_only(dbfi_cfg(DBFI_PROD_BASE_URL, true))?;
        let body = json!({ "In": {} });

        for forbidden_path in [
            DBFI_KR_ORDER_PATH,
            DBFI_KR_CANCEL_PATH,
            DBFI_US_ORDER_PATH,
            "/api/v1/trading/overseas-stock/order-cancel",
            "/oauth2/token",
            "/api/v1/trading/kr-stock/inquiry/balance/../../order",
            "/api/v1/quote/kr-stock/inquiry/price?injected=1",
        ] {
            assert_eq!(
                rt.block_on(local_transport.post_read_object(
                    forbidden_path,
                    &body,
                    None,
                    deadline,
                )),
                Err("dbfi_non_readonly_post_path_forbidden".to_owned()),
            );
            assert_eq!(
                rt.block_on(ext_transport.post_read_object(forbidden_path, &body, None, deadline)),
                Err("dbfi_non_readonly_post_path_forbidden".to_owned()),
            );
        }
        assert_eq!(server.hit_count(), 0);

        let ok_res =
            rt.block_on(local_transport.post_read_object(KR_QUOTE_PATH, &body, None, deadline));
        assert!(
            ok_res.is_ok(),
            "allowlisted inquiry path must pass: {ok_res:?}"
        );
        assert_eq!(server.hit_count(), 1);
        server.stop()
    }
}
