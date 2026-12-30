/*!
 * Shared local-loopback mock `Format`, `Decoder`, and HTTP/1.1 request reader
 * used across the `kalita-provider` transport integration test suites.
 */
use kalita_core::{
    Call, Fault, Finish, Json, Reply, RunStatus, Session, Usage, VERSION, Wire, ports::Request,
};
use kalita_provider::{Decoder, Endpoint, Failure, Format, Http};
use serde_json::json;
use std::{io::Read, net::TcpStream, sync::Arc, time::Duration};

pub struct MockFormat;

impl Wire for MockFormat {
    fn result(&self, _call: &Call, _status: RunStatus, text: &str) -> Json {
        json!({ "role": "tool", "content": text })
    }

    fn note(&self, text: &str) -> Json {
        json!({ "role": "user", "content": text })
    }
}

struct MockDecoder {
    text: String,
    usage: Usage,
    done: bool,
    eof_fault: Option<String>,
}

impl Decoder for MockDecoder {
    fn event(&mut self, event: Option<&str>, data: &str) -> Result<Option<String>, Failure> {
        match event {
            Some("delta") => {
                self.text.push_str(data);
                Ok(Some(data.to_owned()))
            }
            Some("usage") => {
                let v: Json = serde_json::from_str(data)
                    .map_err(|e| Failure::Fault(Fault::Fatal(e.to_string())))?;
                self.usage.context = v["context"].as_u64().unwrap_or(0);
                self.usage.input = v["input"].as_u64().unwrap_or(0);
                self.usage.cached = v["cached"].as_u64().unwrap_or(0);
                self.usage.cache_write = v["cache_write"].as_u64().unwrap_or(0);
                self.usage.output = v["output"].as_u64().unwrap_or(0);
                Ok(None)
            }
            Some("retry") => Err(Failure::Retry { after_ms: Some(5) }),
            Some("reject") => Err(Failure::Fault(Fault::Rejected(data.to_owned()))),
            Some("eof_fault") => {
                self.eof_fault = Some(data.to_owned());
                Ok(None)
            }
            Some("bad_cost") => {
                self.usage.cost = match data {
                    "nan" => Some(f64::NAN),
                    "inf" => Some(f64::INFINITY),
                    "neg" => Some(-1.0),
                    "neg_zero" => Some(-0.0),
                    _ => None,
                };
                Ok(None)
            }
            Some("done") => {
                self.done = true;
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    fn finish(self: Box<Self>) -> Result<Reply, Failure> {
        if let Some(msg) = self.eof_fault {
            return Err(Failure::Fault(Fault::Rejected(msg)));
        }
        if !self.done {
            return Err(Failure::Retry { after_ms: None });
        }
        Ok(Reply {
            items: vec![json!({ "role": "assistant", "content": self.text })],
            text: self.text,
            calls: Vec::new(),
            finish: Finish::Complete,
            usage: self.usage,
        })
    }
}

impl Format for MockFormat {
    fn name(&self) -> &'static str {
        "mock"
    }

    fn user(&self, text: &str) -> Json {
        json!({ "role": "user", "content": text })
    }

    fn http(&self, endpoint: &Endpoint, key: Option<&str>, request: &Request<'_>) -> Http {
        let mut headers = Vec::new();
        if let Some(k) = key {
            headers.push(("x-api-key".to_owned(), k.to_owned()));
        }
        Http {
            path: "/messages".to_owned(),
            headers,
            body: json!({
                "model": endpoint.model,
                "edited": request.edited,
                "context": request.context,
            }),
        }
    }

    fn decoder(&self) -> Box<dyn Decoder> {
        Box::new(MockDecoder {
            text: String::new(),
            usage: Usage::default(),
            done: false,
            eof_fault: None,
        })
    }

    fn failure(&self, status: u16, body: &str) -> Failure {
        match status {
            400 => Failure::Fault(Fault::Rejected(body.to_owned())),
            413 => Failure::Fault(Fault::Overflow),
            429 | 500..=599 => Failure::Retry { after_ms: None },
            _ => Failure::Fault(Fault::Fatal(format!("status {status}: {body}"))),
        }
    }

    fn portable(&self, context: &[Json]) -> Vec<Json> {
        context.to_vec()
    }
}

pub fn read_http_request(stream: &mut TcpStream) -> String {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let mut header_end = None;
    let mut content_length = 0usize;

    while let Ok(n) = stream.read(&mut buf) {
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
        if header_end.is_none()
            && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
        {
            let end = pos + 4;
            header_end = Some(end);
            let head = String::from_utf8_lossy(&raw[..end]);
            for line in head.lines() {
                if let Some((k, v)) = line.split_once(':')
                    && k.eq_ignore_ascii_case("content-length")
                {
                    content_length = v.trim().parse().unwrap_or(0);
                }
            }
        }
        if let Some(end) = header_end
            && raw.len() >= end + content_length
        {
            break;
        }
    }
    String::from_utf8_lossy(&raw).into_owned()
}

pub fn sample_session() -> Session {
    Session {
        version: VERSION,
        format: "mock".to_owned(),
        model: "test-model".to_owned(),
        root: "/tmp/proj".to_owned(),
        system: "sys".to_owned(),
        tool: json!({ "name": "bash" }),
        parent: None,
    }
}

pub fn mock_endpoint(base_url: String) -> Endpoint {
    Endpoint {
        format: Arc::new(MockFormat),
        base_url,
        model: "test-model".to_owned(),
        key_env: None,
        window: 10_000,
        headers: vec![("x-custom".to_owned(), "yes".to_owned())],
        extra: json!({}),
        price: None,
        cache_ttl_s: 300,
    }
}
