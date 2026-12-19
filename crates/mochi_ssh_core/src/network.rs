//! User-initiated network diagnostics. No credentials or requests are persisted.
use anyhow::{bail, Context, Result};
use reqwest::{
    blocking::Client,
    header::{HeaderMap, HeaderName, HeaderValue},
    Method, Url,
};
use serde_json::{json, Value};
use std::{
    io::Read,
    net::{TcpStream, ToSocketAddrs},
    time::{Duration, Instant},
};

pub fn web_url(value: &str) -> Result<Url> {
    if value.len() > 8192 {
        bail!("地址过长");
    }
    let url = Url::parse(value.trim()).context("请输入完整的 http:// 或 https:// 地址")?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || matches!(url.host_str(), Some("tauri.localhost" | "ipc.localhost"))
    {
        bail!("只允许 HTTP/HTTPS 网页，地址中不能包含用户名或密码");
    }
    Ok(url)
}

pub fn tcp_test(input: &Value) -> Result<Value> {
    let host = input["host"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']');
    if host.is_empty()
        || host.len() > 253
        || host
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '@' | '\\'))
    {
        bail!("请输入主机名或 IP，不含协议和路径");
    }
    let port = crate::model::port(&input["port"], 0)?;
    if port == 0 {
        bail!("请输入 1–65535 的端口");
    }
    let start = Instant::now();
    let addresses: Vec<_> = (host, port).to_socket_addrs()?.take(16).collect();
    let mut last_error = "未找到服务器地址".to_owned();
    for address in addresses {
        let Some(remaining) = Duration::from_secs(8).checked_sub(start.elapsed()) else {
            break;
        };
        match TcpStream::connect_timeout(&address, remaining.min(Duration::from_secs(3))) {
            Ok(stream) => {
                drop(stream);
                return Ok(
                    json!({"connected":true,"address":address.to_string(),"elapsedMs":start.elapsed().as_millis()}),
                );
            }
            Err(e) => last_error = e.to_string(),
        }
    }
    Ok(json!({"connected":false,"error":last_error,"elapsedMs":start.elapsed().as_millis()}))
}

pub fn http_test(input: &Value) -> Result<Value> {
    let url = web_url(input["url"].as_str().unwrap_or_default())?;
    let method = input["method"].as_str().unwrap_or("GET");
    if !["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"].contains(&method) {
        bail!("不支持的 HTTP 方法");
    }
    let body = input["body"].as_str().unwrap_or_default();
    if body.len() > 262144 {
        bail!("请求正文最多 256 KB");
    }
    let mut headers = HeaderMap::new();
    if let Some(values) = input["headers"].as_object() {
        if values.len() > 64 || input["headers"].to_string().len() > 32768 {
            bail!("请求头过大");
        }
        for (name, value) in values {
            headers.insert(
                HeaderName::from_bytes(name.as_bytes())?,
                HeaderValue::from_str(value.as_str().context("请求头的值必须是字符串")?)?,
            );
        }
    } else if !input["headers"].is_null() {
        bail!("请求头需要 JSON 对象");
    }
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let start = Instant::now();
    let mut response = client
        .request(Method::from_bytes(method.as_bytes())?, url)
        .headers(headers)
        .body(body.to_owned())
        .send()?;
    let headers: Vec<_> = response
        .headers()
        .iter()
        .map(|(k, v)| json!({"name":k.as_str(),"value":v.to_str().unwrap_or("(二进制值)")}))
        .collect();
    let status = response.status().as_u16();
    let final_url = response.url().to_string();
    let mut bytes = Vec::new();
    response.by_ref().take(65537).read_to_end(&mut bytes)?;
    let truncated = bytes.len() > 65536;
    bytes.truncate(65536);
    Ok(
        json!({"status":status,"url":final_url,"headers":headers,"body":String::from_utf8_lossy(&bytes),"truncated":truncated,"bytes":bytes.len(),"elapsedMs":start.elapsed().as_millis()}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, net::TcpListener, thread};
    #[test]
    fn rejects_privileged_urls_and_bad_requests() {
        for url in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "tauri://localhost",
            "http://tauri.localhost",
            "http://user:pass@localhost",
            "ftp://localhost",
        ] {
            assert!(web_url(url).is_err(), "{url}");
        }
        assert!(web_url("http://[::1]:8080/a").is_ok());
        assert!(http_test(&json!({"url":"http://localhost","method":"CONNECT"})).is_err());
        assert!(tcp_test(&json!({"host":"http://localhost","port":80})).is_err());
        assert!(tcp_test(&json!({"host":"localhost","port":0})).is_err());
    }
    #[test]
    fn local_tcp_success_and_refusal() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert_eq!(
            tcp_test(&json!({"host":"127.0.0.1","port":port})).unwrap()["connected"],
            true
        );
        drop(listener);
        assert_eq!(
            tcp_test(&json!({"host":"127.0.0.1","port":port})).unwrap()["connected"],
            false
        );
    }
    #[test]
    fn http_reports_error_status_and_bounds_response() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let worker = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0; 4096];
            let _ = stream.read(&mut request);
            stream
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 70000\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
            let _ = stream.write_all(&vec![b'x'; 70000]);
        });
        let result = http_test(&json!({"url":format!("http://127.0.0.1:{port}/missing")})).unwrap();
        assert_eq!(result["status"], 404);
        assert_eq!(result["truncated"], true);
        assert_eq!(result["body"].as_str().unwrap().len(), 65536);
        worker.join().unwrap();
    }
    #[test]
    fn http_sends_method_headers_body_and_does_not_follow_redirects() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let worker = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut request = Vec::new();
            let mut buffer = [0; 1024];
            loop {
                let count = stream.read(&mut buffer).unwrap();
                if count == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..count]);
                if request.ends_with(b"hello") {
                    break;
                }
            }
            stream.write_all(b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/should-not-follow\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            String::from_utf8(request).unwrap()
        });
        let result=http_test(&json!({"url":format!("http://127.0.0.1:{port}/echo"),"method":"POST","headers":{"X-Probe":"custom"},"body":"hello"})).unwrap();
        assert_eq!(result["status"], 302);
        let request = worker.join().unwrap();
        assert!(request.starts_with("POST /echo HTTP/1.1\r\n"));
        assert!(request.to_lowercase().contains("x-probe: custom\r\n"));
        assert!(request.ends_with("hello"));
    }
}
