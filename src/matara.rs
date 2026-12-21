//! Matara's runtime REST API over HTTP.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use reqwest::{Method, Response, StatusCode};
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::model::{DesiredState, Floor, Report, Run, RunState, Secret};
use crate::ports::{Error, Matara};

pub struct Http {
    base: String,
    http: reqwest::Client,
    stations: Mutex<HashMap<String, Launch>>,
}

/// What a Run needs from its Station and the Station's Revision. Both are frozen once a Work Order uses them.
#[derive(Clone)]
struct Launch {
    name: String,
    image: Option<String>,
}

/// One entry of `GET /floors/{id}/runs`.
#[derive(Deserialize)]
struct RunEntry {
    work_item_id: String,
    station_id: String,
    desired_state: DesiredState,
    state: Option<RunState>,
}

#[derive(Deserialize)]
struct StationData {
    name: String,
    revision_id: String,
}

#[derive(Deserialize)]
struct RevisionData {
    #[serde(default)]
    runtime: serde_json::Value,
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
            stations: Mutex::new(HashMap::new()),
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

    async fn get<T: DeserializeOwned>(&self, token: &Secret, path: &str) -> Result<T, Error> {
        let data: Data<T> = Self::send(self.request(Method::GET, token, path), path)
            .await?
            .json()
            .await
            .map_err(|e| Error::Other(format!("GET {path}: {e}")))?;
        Ok(data.data)
    }

    async fn launch(&self, token: &Secret, station_id: &str) -> Result<Launch, Error> {
        if let Some(known) = self.stations.lock().unwrap().get(station_id) {
            return Ok(known.clone());
        }
        let station: StationData = self.get(token, &format!("/stations/{station_id}")).await?;
        let revision: RevisionData = self
            .get(token, &format!("/revisions/{}", station.revision_id))
            .await?;
        let launch = Launch {
            name: station.name,
            image: revision.runtime["docker"]["image"]
                .as_str()
                .map(str::to_owned),
        };
        self.stations
            .lock()
            .unwrap()
            .insert(station_id.to_owned(), launch.clone());
        Ok(launch)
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
        let entries: Vec<RunEntry> = self.all(token, &format!("/floors/{floor}/runs")).await?;
        let mut runs = Vec::with_capacity(entries.len());
        for entry in entries {
            let launch = self.launch(token, &entry.station_id).await?;
            runs.push(Run {
                work_item_id: entry.work_item_id,
                supplying_station_id: entry.station_id,
                station_name: launch.name,
                desired_state: entry.desired_state,
                state: entry.state,
                image: launch.image,
            });
        }
        Ok(runs)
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

    async fn serve(listener: &TcpListener, body: &str) -> String {
        let (socket, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(socket);
        let mut request = String::new();
        while !request.ends_with("\r\n\r\n") {
            assert_ne!(stream.read_line(&mut request).await.unwrap(), 0);
        }
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        stream
            .get_mut()
            .write_all(response.as_bytes())
            .await
            .unwrap();
        request.lines().next().unwrap().to_owned()
    }

    #[tokio::test]
    async fn runs_take_the_station_name_and_the_revision_image_and_read_each_station_once() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http = Http::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let entry = |id: &str| {
            format!(
                r#"{{"work_item_id":"{id}","station_id":"st-1","desired_state":{{"value":"running","reason":null,"detail":null,"since":"2026-12-21T00:00:00Z","run":0}},"state":null}}"#
            )
        };
        let list = format!(
            r#"{{"data":[{},{}],"next_after":null}}"#,
            entry("wi-1"),
            entry("wi-2")
        );
        let server = tokio::spawn(async move {
            let mut lines = Vec::new();
            lines.push(serve(&listener, &list).await);
            lines.push(
                serve(
                    &listener,
                    r#"{"data":{"name":"qa-design","revision_id":"rev-1"}}"#,
                )
                .await,
            );
            lines.push(
                serve(
                    &listener,
                    r#"{"data":{"runtime":{"docker":{"image":"mine:dev"}}}}"#,
                )
                .await,
            );
            lines.push(serve(&listener, &list).await);
            lines
        });
        let token = Secret::new("runtime-token");
        let first = http.runs(&token, "floor-1").await.unwrap();
        let second = http.runs(&token, "floor-1").await.unwrap();
        let lines = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(lines[0], "GET /runtime/v1/floors/floor-1/runs HTTP/1.1");
        assert_eq!(lines[1], "GET /runtime/v1/stations/st-1 HTTP/1.1");
        assert_eq!(lines[2], "GET /runtime/v1/revisions/rev-1 HTTP/1.1");
        assert_eq!(first.len(), 2);
        for run in first.iter().chain(&second) {
            assert_eq!(run.station_name, "qa-design");
            assert_eq!(run.supplying_station_id, "st-1");
            assert_eq!(run.image.as_deref(), Some("mine:dev"));
        }
    }
}
