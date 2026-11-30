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
            base: format!("{base}/rest/v1"),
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

    async fn runner_token(&self, token: &Secret, item: &str) -> Result<Secret, Error> {
        let path = format!("/items/{item}/runner-token");
        let request = self.request(Method::POST, token, &path);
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
        let path = format!("/items/{item}/actual");
        let request = self.request(Method::PUT, token, &path).json(report);
        Self::send(request, &path).await.map(drop)
    }
}
