//! Matara's runtime REST API over HTTP.

use std::time::Duration;

use reqwest::{Method, Response, StatusCode};
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::model::{Floor, Report, Run, Secret};
use crate::ports::{Error, Matara};

pub struct Http {
    base: String,
    http: reqwest::Client,
}

#[derive(Deserialize)]
struct Page<T> {
    data: Vec<T>,
    next_after: Option<String>,
}

#[derive(Deserialize)]
struct Data<T> {
    data: T,
}

#[derive(Deserialize)]
struct RunnerToken {
    token: String,
}

impl Http {
    pub fn new(base: &str) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Http {
            base: format!("{base}/runtime/v1"),
            http,
        })
    }

    fn request(&self, method: Method, token: &Secret, path: &str) -> reqwest::RequestBuilder {
        self.http
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(token.expose())
    }

    async fn send(request: reqwest::RequestBuilder, path: &str) -> Result<Response, Error> {
        let response = request
            .send()
            .await
            .map_err(|e| Error::Other(format!("{path}: {e}")))?;
        match response.status() {
            StatusCode::UNAUTHORIZED => Err(Error::Unauthorized),
            StatusCode::NOT_FOUND => Err(Error::NotFound),
            status if status.is_success() => Ok(response),
            status => Err(Error::Other(format!("{path}: {status}"))),
        }
    }

    /// Read every page using the server's default limit.
    async fn all<T: DeserializeOwned>(&self, token: &Secret, path: &str) -> Result<Vec<T>, Error> {
        let mut out = Vec::new();
        let mut after = None;
        loop {
            let request = self.request(Method::GET, token, path);
            let request = match &after {
                Some(cursor) => request.query(&[("after", cursor)]),
                None => request,
            };
            let page: Page<T> = Self::send(request, path)
                .await?
                .json()
                .await
                .map_err(|e| Error::Other(format!("GET {path}: {e}")))?;
            out.extend(page.data);
            match page.next_after {
                Some(cursor) => after = Some(cursor),
                None => return Ok(out),
            }
        }
    }
}

impl Matara for Http {
    async fn floors(&self, token: &Secret) -> Result<Vec<Floor>, Error> {
        self.all(token, "/floors").await
    }

    async fn runs(&self, token: &Secret, floor: &str) -> Result<Vec<Run>, Error> {
        self.all(token, &format!("/floors/{floor}/runs")).await
    }

    async fn runner_token(&self, token: &Secret, item: &str, run: i64) -> Result<Secret, Error> {
        let path = format!("/items/{item}/runner-token");
        let request = self
            .request(Method::POST, token, &path)
            .json(&serde_json::json!({ "run": run }));
        let minted: Data<RunnerToken> = Self::send(request, &path)
            .await?
            .json()
            .await
            .map_err(|e| Error::Other(format!("POST {path}: {e}")))?;
        if minted.data.token.is_empty() {
            return Err(Error::Other(format!("POST {path}: empty runner token")));
        }
        Ok(Secret::new(minted.data.token))
    }

    async fn report(&self, token: &Secret, item: &str, report: &Report) -> Result<(), Error> {
        let path = format!("/items/{item}/run/state");
        let request = self.request(Method::PUT, token, &path).json(report);
        Self::send(request, &path).await.map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn runner_token_posts_the_assigned_run_as_a_json_integer() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http = Http::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let mut request = String::new();
            while !request.ends_with("\r\n\r\n") {
                assert_ne!(stream.read_line(&mut request).await.unwrap(), 0);
            }
            assert!(request.starts_with("POST /runtime/v1/items/item-1/runner-token HTTP/1.1\r\n"));
            let headers = request.to_ascii_lowercase();
            assert!(
                headers
                    .lines()
                    .any(|line| line == "content-type: application/json")
            );
            let length = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "))
                .unwrap()
                .parse()
                .unwrap();
            let mut body = vec![0; length];
            stream.read_exact(&mut body).await.unwrap();
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                serde_json::json!({"run": 17})
            );
            let body = r#"{"data":{"token":"minted-token"}}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream
                .get_mut()
                .write_all(response.as_bytes())
                .await
                .unwrap();
        });

        let minted = http
            .runner_token(&Secret::new("runtime-token"), "item-1", 17)
            .await;
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(minted.unwrap().expose(), "minted-token");
    }
}
