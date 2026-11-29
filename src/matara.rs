//! Matara's REST API over HTTP.

use std::time::Duration;

use reqwest::{Method, StatusCode};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::model::{Floor, Report, Run, Secret};
use crate::ports::{Account, Error, Matara, Minted, TokenInfo};

pub struct Http {
    base: String,
    http: reqwest::Client,
}

#[derive(Deserialize)]
struct Page<T> {
    data: Vec<T>,
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
struct AccountOut {
    id: String,
    name: String,
    role: Option<String>,
    status: String,
}

#[derive(Deserialize)]
struct TokenOut {
    id: String,
    revoked_at: Option<String>,
    secret: Option<String>,
}

#[derive(Deserialize)]
struct GrantOut {
    purpose: String,
}

#[derive(Deserialize)]
struct RevisionOut {
    #[serde(default)]
    runtime: Value,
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

    async fn call(
        &self,
        method: Method,
        token: &Secret,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, Error> {
        let mut req = self
            .http
            .request(method.clone(), format!("{}{path}", self.base))
            .bearer_auth(token.expose());
        if method != Method::GET {
            req = req.header("Idempotency-Key", uuid::Uuid::new_v4().to_string());
        }
        if let Some(b) = body {
            req = req.json(&b);
        }
        let res = req
            .send()
            .await
            .map_err(|e| Error::Other(format!("{method} {path}: {e}")))?;
        match res.status() {
            StatusCode::UNAUTHORIZED => Err(Error::Unauthorized),
            StatusCode::NOT_FOUND => Err(Error::NotFound),
            StatusCode::NO_CONTENT => Ok(Value::Null),
            s if s.is_success() => res
                .json()
                .await
                .map_err(|e| Error::Other(format!("{method} {path}: {e}"))),
            s => {
                let text = res.text().await.unwrap_or_default();
                let text: String = text.chars().take(300).collect();
                Err(Error::Other(format!("{method} {path}: {s}: {text}")))
            }
        }
    }

    async fn get<T: DeserializeOwned>(&self, token: &Secret, path: &str) -> Result<T, Error> {
        let v = self.call(Method::GET, token, path, None).await?;
        serde_json::from_value(v).map_err(|e| Error::Other(format!("GET {path}: {e}")))
    }

    /// Every page of a collection.
    async fn all<T: DeserializeOwned>(&self, token: &Secret, path: &str) -> Result<Vec<T>, Error> {
        let mut out = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let mut p = format!("{path}?limit=200");
            if let Some(a) = &after {
                p += &format!("&after={}", urlencode(a));
            }
            let page: Page<T> = self.get(token, &p).await?;
            out.extend(page.data);
            match page.next_cursor {
                Some(c) => after = Some(c),
                None => return Ok(out),
            }
        }
    }
}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

impl Matara for Http {
    async fn floors(&self, token: &Secret) -> Result<Vec<Floor>, Error> {
        self.all(token, "/floors").await
    }

    async fn accounts(&self, token: &Secret) -> Result<Vec<Account>, Error> {
        let a: Vec<AccountOut> = self.all(token, "/service_accounts").await?;
        Ok(a.into_iter()
            .map(|a| Account {
                id: a.id,
                name: a.name,
                role: a.role,
                status: a.status,
            })
            .collect())
    }

    async fn create_account(&self, token: &Secret, name: &str) -> Result<Account, Error> {
        let body = json!({"name": name, "role": "viewer"});
        let v = self
            .call(Method::POST, token, "/service_accounts", Some(body))
            .await?;
        let a: AccountOut = serde_json::from_value(v).map_err(|e| Error::Other(e.to_string()))?;
        Ok(Account {
            id: a.id,
            name: a.name,
            role: a.role,
            status: a.status,
        })
    }

    async fn grant(&self, token: &Secret, account: &str, floor: &str) -> Result<String, Error> {
        let g: GrantOut = self
            .get(
                token,
                &format!("/service_accounts/{account}/floor_grants/{floor}"),
            )
            .await?;
        Ok(g.purpose)
    }

    async fn put_grant(
        &self,
        token: &Secret,
        account: &str,
        floor: &str,
        purpose: &str,
    ) -> Result<(), Error> {
        let path = format!("/service_accounts/{account}/floor_grants/{floor}");
        self.call(Method::PUT, token, &path, Some(json!({"purpose": purpose})))
            .await
            .map(drop)
    }

    async fn tokens(&self, token: &Secret, account: &str) -> Result<Vec<TokenInfo>, Error> {
        let t: Vec<TokenOut> = self
            .all(token, &format!("/service_accounts/{account}/api_tokens"))
            .await?;
        Ok(t.into_iter()
            .map(|t| TokenInfo {
                id: t.id,
                revoked_at: t.revoked_at,
            })
            .collect())
    }

    async fn create_token(
        &self,
        token: &Secret,
        account: &str,
        name: &str,
        scopes: &[&str],
    ) -> Result<Minted, Error> {
        let path = format!("/service_accounts/{account}/api_tokens");
        let v = self
            .call(
                Method::POST,
                token,
                &path,
                Some(json!({"name": name, "scopes": scopes})),
            )
            .await?;
        let t: TokenOut = serde_json::from_value(v).map_err(|e| Error::Other(e.to_string()))?;
        let secret = t
            .secret
            .map(Secret::new)
            .ok_or_else(|| Error::Other("the new token came without its secret".into()))?;
        Ok(Minted { id: t.id, secret })
    }

    async fn revoke_token(&self, token: &Secret, id: &str) -> Result<(), Error> {
        self.call(Method::DELETE, token, &format!("/api_tokens/{id}"), None)
            .await
            .map(drop)
    }

    async fn runs(&self, token: &Secret, floor: &str) -> Result<Vec<Run>, Error> {
        self.all(token, &format!("/floors/{floor}/runs")).await
    }

    async fn runtime(&self, token: &Secret, revision: &str) -> Result<Value, Error> {
        let r: RevisionOut = self
            .get(token, &format!("/floor_revisions/{revision}"))
            .await?;
        Ok(r.runtime)
    }

    async fn report(&self, token: &Secret, item: &str, report: &Report) -> Result<(), Error> {
        let body = serde_json::to_value(report).map_err(|e| Error::Other(e.to_string()))?;
        self.call(
            Method::PUT,
            token,
            &format!("/work_items/{item}/actual"),
            Some(body),
        )
        .await
        .map(drop)
    }
}
