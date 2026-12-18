use crate::{
    database::Database,
    error::{CouchError, CouchResult},
    management::{ClusterSetup, ClusterSetupGetResponse, EnsureDbsExist, Membership},
    types::system::{CouchResponse, CouchStatus, DbInfo},
};
use base64::engine::general_purpose;
use reqwest::{
    Method, RequestBuilder, StatusCode, Url,
    header::{self, CONTENT_TYPE, HeaderMap, HeaderValue, REFERER, USER_AGENT},
};
#[cfg(not(target_arch = "wasm32"))]
use std::time::Duration;
use std::{collections::HashMap, io::Write};

fn construct_json_headers(uri: Option<&str>) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(USER_AGENT, HeaderValue::from_static("reqwest"));
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

    if let Some(u) = uri {
        headers.insert(REFERER, HeaderValue::from_str(u).unwrap());
    }

    headers
}

fn parse_server(uri: &str) -> CouchResult<Url> {
    let parsed_url = Url::parse(uri)?;
    assert!(!parsed_url.cannot_be_a_base());
    Ok(parsed_url)
}

pub(crate) async fn is_accepted(request: RequestBuilder) -> bool {
    if let Ok(res) = request.send().await {
        res.status() == StatusCode::ACCEPTED
    } else {
        false
    }
}

pub(crate) async fn is_ok(request: RequestBuilder) -> bool {
    if let Ok(res) = request.send().await {
        let status = res.status();
        status.is_success() || status == StatusCode::NOT_MODIFIED
    } else {
        false
    }
}

/// Client handles the URI manipulation logic and the HTTP calls to the `CouchDB` REST API.
/// It is also responsible for the creation/access/destruction of databases.
#[derive(Debug, Clone)]
#[allow(clippy::struct_field_names)]
pub struct Client {
    client: reqwest::Client,
    uri: Url,
    pub db_prefix: String,
}

const TEST_DB_HOST: &str = "http://localhost:5984";
const TEST_DB_USER: &str = "admin";
const TEST_DB_PW: &str = "password";
const DEFAULT_TIME_OUT: u64 = 10;

impl Client {
    /// new creates a new Couch client with a default timeout of 10 seconds.
    /// The timeout is applied from when the request starts connecting until the response body has finished.
    /// The URI has to be in this format: <http://hostname:5984>, for example: <http://192.168.64.5:5984>
    ///
    /// # Errors
    /// Returns a `CouchError` if the URI is invalid.
    pub fn new(uri: &str, username: &str, password: &str) -> CouchResult<Client> {
        Client::new_with_timeout(uri, Some(username), Some(password), Some(DEFAULT_TIME_OUT))
    }

    /// `new_no_auth` creates a new Couch client with a default timeout of 10 seconds. *Without authentication*.
    /// The timeout is applied from when the request starts connecting until the response body has finished.
    /// The URI has to be in this format: <http://hostname:5984>, for example: <http://192.168.64.5:5984>
    ///
    /// # Errors
    /// Returns a `CouchError` if the URI is invalid.
    pub fn new_no_auth(uri: &str) -> CouchResult<Client> {
        Client::new_with_timeout(uri, None, None, Some(DEFAULT_TIME_OUT))
    }

    /// `new_local_test` creates a new Couch client *for testing purposes* with a default timeout of 10 seconds.
    /// The timeout is applied from when the request starts connecting until the response body has finished.
    /// The URI that will be used is: <http://hostname:5984>, with a username of "admin" and a password
    /// of "password". Use this only for testing!!!
    ///
    /// # Errors
    /// Returns a `CouchError` if the URI is invalid.
    pub fn new_local_test() -> CouchResult<Client> {
        Client::new_with_timeout(
            TEST_DB_HOST,
            Some(TEST_DB_USER),
            Some(TEST_DB_PW),
            Some(DEFAULT_TIME_OUT),
        )
    }

    /// `new_with_timeout` creates a new Couch client. The URI has to be in this format: <http://hostname:5984>,
    /// The timeout is applied from when the request starts connecting until the response body has finished.
    /// Timeout is in seconds.
    ///
    /// # Panics
    /// Panics when the AUTHORIZATION header can not be set on the request.
    ///
    /// # Errors
    /// Returns a `CouchError` if the URI is invalid.
    pub fn new_with_timeout(
        uri: &str,
        username: Option<&str>,
        password: Option<&str>,
        #[cfg(target_arch = "wasm32")] _timeout: Option<u64>,
        #[cfg(not(target_arch = "wasm32"))] timeout: Option<u64>,
    ) -> CouchResult<Client> {
        let mut headers = HeaderMap::new();

        if let Some(username) = username {
            let mut header_value = b"Basic ".to_vec();
            {
                let mut encoder = base64::write::EncoderWriter::new(&mut header_value, &general_purpose::STANDARD);
                // The unwraps here are fine because Vec::write* is infallible.
                write!(encoder, "{username}:").unwrap();
                if let Some(password) = password {
                    write!(encoder, "{password}").unwrap();
                }
            }

            let auth_header = HeaderValue::from_bytes(&header_value).expect("can not set AUTHORIZATION header");
            headers.insert(header::AUTHORIZATION, auth_header);
        }

        #[cfg_attr(target_arch = "wasm32", allow(unused_mut))]
        let mut client_builder = reqwest::Client::builder().default_headers(headers);

        #[cfg(not(target_arch = "wasm32"))]
        {
            client_builder = client_builder.gzip(true);

            if let Some(t) = timeout {
                client_builder = client_builder.timeout(Duration::new(t, 0));
            }
        }

        Ok(Client {
            client: client_builder.build()?,
            uri: parse_server(uri)?,
            db_prefix: String::new(),
        })
    }

    /// Set the URI of the client
    ///
    /// # Errors
    /// Returns a `CouchError` if the URI is invalid.
    pub fn set_uri(&mut self, uri: &str) -> CouchResult<&Self> {
        self.uri = parse_server(uri)?;
        Ok(self)
    }

    pub fn set_prefix(&mut self, prefix: String) -> &Self {
        self.db_prefix = prefix;
        self
    }

    /// List the databases in `CouchDB`
    ///
    /// Usage:
    /// ```
    /// use std::error::Error;
    ///
    /// const DB_HOST: &str = "http://localhost:5984";
    /// const DB_USER: &str = "admin";
    /// const DB_PW: &str = "password";
    /// const TEST_DB: &str = "test_db";
    ///
    /// #[tokio::main]
    /// async fn main() -> Result<(), Box<dyn Error>> {
    ///     let client = couch_rs::Client::new(DB_HOST, DB_USER, DB_PW)?;
    ///     let db = client.db(TEST_DB).await?;
    ///     let dbs = client.list_dbs().await?;
    ///     dbs.iter().for_each(|db| println!("Database: {}", db));
    ///     Ok(())
    /// }
    ///```
    ///
    /// # Errors
    /// Returns a `CouchError` if the request fails.
    pub async fn list_dbs(&self) -> CouchResult<Vec<String>> {
        let response = self.get("/_all_dbs", None).send().await?;
        let data = response.json().await?;

        Ok(data)
    }

    fn build_dbname(&self, dbname: &str) -> CouchResult<String> {
        // Same path-segment encoding as document/design ids: encode `/` and `+` (and other
        // URL-significant chars), but leave CouchDB-allowed name chars like `_` unencoded.
        crate::document_id::validate_non_empty(dbname, "database name")?;
        let dbname = crate::document_id::encode_path_segment(dbname);
        Ok(format!("{}{dbname}", self.db_prefix))
    }

    /// Connect to an existing database, or create a new one, when this one does not exist.
    ///
    /// # Errors
    /// Returns a `CouchError` if the request fails.
    pub async fn db(&self, dbname: &str) -> CouchResult<Database> {
        let name = self.build_dbname(dbname)?;

        let db = Database::new(name.clone(), self.clone());

        let head_response = self
            .head(&name, None)
            .headers(construct_json_headers(None))
            .send()
            .await?;

        match head_response.status() {
            StatusCode::OK => Ok(db),
            _ => self.make_db(dbname).await,
        }
    }

    /// Create a new database with the given name
    ///
    /// # Errors
    /// Returns a `CouchError` if the request fails.
    pub async fn make_db(&self, dbname: &str) -> CouchResult<Database> {
        let name = self.build_dbname(dbname)?;

        let db = Database::new(name.clone(), self.clone());

        let put_response = self
            .put(&name, String::default())
            .headers(construct_json_headers(None))
            .send()
            .await?;

        let status = put_response.status();
        let s: CouchResponse = put_response.json().await?;

        if let Some(true) = s.ok {
            Ok(db)
        } else {
            let err = s.error.unwrap_or_else(|| s!("unspecified error"));
            Err(CouchError::new(err, status))
        }
    }

    /// Destroy the database with the given name
    ///
    /// # Errors
    /// Returns a `CouchError` if the request fails.
    pub async fn destroy_db(&self, dbname: &str) -> CouchResult<bool> {
        let response = self
            .delete(&self.build_dbname(dbname)?, None)
            .headers(construct_json_headers(None))
            .send()
            .await?;

        let s: CouchResponse = response.json().await?;

        Ok(s.ok.unwrap_or(false))
    }

    #[cfg(feature = "integration-tests")]
    /// Checks if a database exists
    ///
    /// Usage:
    /// ```
    /// use couch_rs::error::CouchResult;
    ///
    /// const TEST_DB: &str = "test_db";
    ///
    /// #[tokio::main]
    /// async fn main() -> CouchResult<()> {
    ///     let client = couch_rs::Client::new_local_test()?;
    ///     let db = client.db(TEST_DB).await?;
    ///
    ///     if client.exists(TEST_DB).await? {
    ///         println!("The database exists");
    ///     }
    ///
    ///     return Ok(());
    /// }
    /// ```
    ///
    /// # Errors
    /// Returns a `CouchError` if the request fails.
    pub async fn exists(&self, dbname: &str) -> CouchResult<bool> {
        let result = self.head(&self.build_dbname(dbname)?, None).send().await?;
        Ok(result.status().is_success())
    }

    /// Gets information about the specified database.
    /// See [common](https://docs.couchdb.org/en/stable/api/database/common.html) for more details.
    ///
    /// # Errors
    /// Returns a `CouchError` if the request fails.
    pub async fn get_info(&self, dbname: &str) -> CouchResult<DbInfo> {
        let response = self
            .get(&self.build_dbname(dbname)?, None)
            .send()
            .await?
            .error_for_status()?;
        let info = response.json().await?;
        Ok(info)
    }

    /// Returns meta information about the instance. The response contains information about the server,
    /// including a welcome message and the version of the server.
    /// See [common](https://docs.couchdb.org/en/stable/api/server/common.html) for more details.
    ///
    /// # Errors
    /// Returns a `CouchError` if the request fails.
    pub async fn check_status(&self) -> CouchResult<CouchStatus> {
        let response = self.get("", None).headers(construct_json_headers(None)).send().await?;

        let status = response.json().await?;
        Ok(status)
    }

    /// Returns membership information about the cluster.
    /// See [_membership](https://docs.couchdb.org/en/latest/api/server/common.html?#membership) for more details.
    ///
    /// # Errors
    /// Returns a `CouchError` if the request fails.
    pub async fn membership(&self) -> CouchResult<Membership> {
        let response = self.get("/_membership", None).send().await?;
        let membership = response.json().await?;
        Ok(membership)
    }

    /// Returns `cluster_setup` information about the cluster.
    /// See [_cluster_setup](https://docs.couchdb.org/en/latest/api/server/common.html?#cluster-setup) for more details.
    ///
    /// # Errors
    /// Returns a `CouchError` if the request fails.
    pub async fn cluster_setup(&self, request: EnsureDbsExist) -> CouchResult<ClusterSetup> {
        let ensure_dbs_array = serde_json::to_value(&request.ensure_dbs_exist)?;
        let ensure_dbs_arrays = serde_json::to_string(&ensure_dbs_array)?;
        let response = self
            .get("/_cluster_setup", None)
            .query(&[("ensure_dbs_exist", &ensure_dbs_arrays)])
            .send()
            .await?;
        let response: ClusterSetupGetResponse = response.json().await?;
        Ok(response.state)
    }

    pub fn req(&self, method: Method, path: &str, opts: Option<&HashMap<String, String>>) -> RequestBuilder {
        let mut uri = self.uri.clone();
        uri.set_path(path);

        if let Some(map) = opts {
            let mut qp = uri.query_pairs_mut();
            for (k, v) in map {
                qp.append_pair(k, v);
            }
        }

        self.client
            .request(method, uri.as_str())
            .headers(construct_json_headers(Some(uri.as_str())))
    }

    pub(crate) fn get(&self, path: &str, args: Option<&HashMap<String, String>>) -> RequestBuilder {
        self.req(Method::GET, path, args)
    }

    pub(crate) fn post(&self, path: &str, body: String) -> RequestBuilder {
        self.req(Method::POST, path, None).body(body)
    }

    pub(crate) fn put(&self, path: &str, body: String) -> RequestBuilder {
        self.req(Method::PUT, path, None).body(body)
    }

    pub(crate) fn head(&self, path: &str, args: Option<&HashMap<String, String>>) -> RequestBuilder {
        self.req(Method::HEAD, path, args)
    }

    pub(crate) fn delete(&self, path: &str, args: Option<&HashMap<String, String>>) -> RequestBuilder {
        self.req(Method::DELETE, path, args)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn empty_dbname_is_rejected_without_http() {
        let client = Client::new("http://127.0.0.1:1", "u", "p").unwrap();
        let err = client.db("").await.expect_err("empty dbname must fail");
        assert_eq!(err.status(), Some(StatusCode::BAD_REQUEST));
        assert!(
            err.to_string().to_lowercase().contains("empty"),
            "error should mention empty name, got: {err}"
        );
    }

    #[tokio::test]
    async fn empty_dbname_rejects_make_db_without_http() {
        let client = Client::new("http://127.0.0.1:1", "u", "p").unwrap();
        let err = client.make_db("").await.expect_err("empty dbname must fail");
        assert_eq!(err.status(), Some(StatusCode::BAD_REQUEST));
    }
}
