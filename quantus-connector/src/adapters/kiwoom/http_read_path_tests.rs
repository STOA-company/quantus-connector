//! Unit tests proving Kiwoom `post_read_object` pins an explicit read-only `(path, api-id)`
//! allowlist and rejects order/cancel/write-TR calls with 0-HTTP on mock and external hosts.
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

    use qb_types::{
        time::{Deadline, UtcInstant},
        Secret,
    };
    use serde_json::json;
    use time::OffsetDateTime;

    use crate::adapters::kiwoom::{
        env::{
            is_allowed_kiwoom_read_post_endpoint, is_allowed_kiwoom_read_post_path, KiwoomEnv,
            KIWOOM_MOCK_BASE_URL, KIWOOM_READ_ONLY_POST_ENDPOINTS, KIWOOM_READ_ONLY_POST_PATHS,
        },
        http::KiwoomTransport,
        types::{KiwoomConfig, KiwoomCredentials},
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

    fn kiwoom_cfg(url: &str, allow_external: bool) -> KiwoomConfig {
        let creds = KiwoomCredentials::new(
            Secret::new("synth-kiwoom-read-guard-token".to_owned()),
            Secret::new("synth-kiwoom-read-guard-appkey".to_owned()),
        )
        .with_expires_dt("20261231235959");
        KiwoomConfig::new(KiwoomEnv::Mock, url, creds)
            .with_approved_external_read_hosts(allow_external)
    }

    #[test]
    fn allowlist_pins_only_readonly_paths_and_tr_pairs() {
        assert_eq!(KIWOOM_READ_ONLY_POST_PATHS.len(), 5);
        assert_eq!(KIWOOM_READ_ONLY_POST_ENDPOINTS.len(), 13);
        for path in KIWOOM_READ_ONLY_POST_PATHS {
            assert!(is_allowed_kiwoom_read_post_path(path));
            assert!(!path.contains("ordr") && !path.contains("order") && !path.contains("oauth"));
        }
        for &(path, api_id) in KIWOOM_READ_ONLY_POST_ENDPOINTS {
            assert!(is_allowed_kiwoom_read_post_endpoint(path, api_id));
        }
        for (path, api_id) in [
            ("/api/dostk/ordr", "kt10000"),
            ("/api/dostk/ordr", "kt10001"),
            ("/api/dostk/ordr", "kt10003"),
            ("/api/dostk/order", "kt00001"),
            ("/api/us/ordr", "ust20000"),
            ("/api/us/ordr", "ust20001"),
            ("/api/us/ordr", "ust20003"),
            ("/oauth2/token", "au10001"),
            ("/api/dostk/acnt", "kt10000"),
            ("/api/dostk/acnt", "kt10003"),
            ("/api/us/acnt", "ust20000"),
            ("/api/us/acnt", "ust20003"),
            ("/api/dostk/acnt/../ordr", "kt00001"),
            ("/api/dostk/acnt?extra=1", "kt00001"),
        ] {
            assert!(!is_allowed_kiwoom_read_post_endpoint(path, api_id));
        }
    }

    #[test]
    fn post_read_object_rejects_order_cancel_and_write_tr_with_zero_http_on_loopback_and_external(
    ) -> TestResult {
        let server = CountingLoopback::start(r#"{"return_code":0,"return_msg":"OK"}"#)?;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let now = UtcInstant::from_offset(OffsetDateTime::from_unix_timestamp(1_795_320_000)?)?;
        let deadline = Deadline::after(Duration::from_secs(3)).ok_or("deadline")?;
        let loopback_origin = format!("{}://{}", "http", server.addr);
        let local_transport = KiwoomTransport::new(kiwoom_cfg(&loopback_origin, false))?;
        let ext_transport = KiwoomTransport::new(kiwoom_cfg(KIWOOM_MOCK_BASE_URL, true))?;
        let body = json!({ "qry_tp": "2" });

        for (forbidden_path, api_id) in [
            ("/api/dostk/ordr", "kt10000"),
            ("/api/dostk/ordr", "kt10001"),
            ("/api/dostk/ordr", "kt10003"),
            ("/api/dostk/order", "kt00001"),
            ("/api/us/ordr", "ust20000"),
            ("/api/us/ordr", "ust20003"),
            ("/oauth2/token", "au10001"),
            ("/api/dostk/acnt", "kt10000"),
            ("/api/dostk/acnt", "kt10003"),
            ("/api/us/acnt", "ust20003"),
            ("/api/dostk/acnt/../ordr", "kt00001"),
            ("/api/dostk/mrkcond?x=1", "ka10004"),
        ] {
            assert_eq!(
                rt.block_on(local_transport.post_read_object(
                    forbidden_path,
                    api_id,
                    &body,
                    None,
                    now,
                    deadline,
                )),
                Err("kiwoom_non_readonly_post_path_forbidden".to_owned()),
            );
            assert_eq!(
                rt.block_on(ext_transport.post_read_object(
                    forbidden_path,
                    api_id,
                    &body,
                    None,
                    now,
                    deadline,
                )),
                Err("kiwoom_non_readonly_post_path_forbidden".to_owned()),
            );
        }
        assert_eq!(server.hit_count(), 0);

        let ok_res = rt.block_on(local_transport.post_read_object(
            "/api/dostk/acnt",
            "kt00001",
            &body,
            None,
            now,
            deadline,
        ));
        assert!(
            ok_res.is_ok(),
            "allowlisted read endpoint must pass: {ok_res:?}"
        );
        assert_eq!(server.hit_count(), 1);
        server.stop()
    }
}
