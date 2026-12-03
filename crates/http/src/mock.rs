//! A local HTTP server for driver tests: answers every request with what a
//! closure returns, and records what it was sent.

use std::{
    sync::{Arc, Mutex},
    thread,
};

#[derive(Clone, Debug)]
pub struct Request {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Request {
    /// A header by case-insensitive name.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).expect("request body is JSON")
    }
}

pub struct Server {
    server: Arc<tiny_http::Server>,
    url: String,
    requests: Arc<Mutex<Vec<Request>>>,
}

impl Server {
    /// Start on a free local port. `respond` returns `(status, body)`.
    pub fn start(respond: impl Fn(&Request) -> (u16, String) + Send + 'static) -> Self {
        let server = Arc::new(tiny_http::Server::http("127.0.0.1:0").expect("bind mock server"));
        let url = format!("http://{}", server.server_addr().to_ip().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (srv, log) = (server.clone(), requests.clone());
        thread::spawn(move || {
            for mut incoming in srv.incoming_requests() {
                let mut body = String::new();
                incoming.as_reader().read_to_string(&mut body).ok();
                let request = Request {
                    method: incoming.method().to_string(),
                    url: incoming.url().to_string(),
                    headers: incoming
                        .headers()
                        .iter()
                        .map(|h| (h.field.to_string(), h.value.to_string()))
                        .collect(),
                    body,
                };
                let (status, text) = respond(&request);
                log.lock().unwrap().push(request);
                let response = tiny_http::Response::from_string(text)
                    .with_status_code(status)
                    .with_header("Content-Type: application/json".parse::<tiny_http::Header>().unwrap());
                incoming.respond(response).ok();
            }
        });
        Self { server, url, requests }
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.server.unblock();
    }
}
