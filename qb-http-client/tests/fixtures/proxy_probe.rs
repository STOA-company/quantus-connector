use qb_http_client::{header::HeaderMap, ReadMethod, ReadRetry};
use qb_types::time::Deadline;
use std::time::Duration;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let port: u16 = std::env::args().nth(1).ok_or("missing port")?.parse()?;
    let url = format!("http://127.0.0.1:{port}/");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let client = ReadRetry::new().map_err(|_| "client failed")?;
        let deadline = Deadline::after(Duration::from_secs(2)).ok_or("deadline overflow")?;
        let mut response = client
            .send(deadline, ReadMethod::Get, &url, HeaderMap::new())
            .await
            .map_err(|_| "request failed")?;
        if response.chunk().await.map_err(|_| "body failed")? != Some(b"target".to_vec()) {
            return Err("wrong response");
        }
        Ok(())
    })?;
    Ok(())
}
