use crate::{
    changes::ChangesStream,
    client::{Client, is_accepted, is_ok},
    document::{DocumentCollection, ID_FIELD, REV_FIELD, TypedCouchDocument},
    document_id::{encode_path_segment, validate_document_id, validate_non_empty},
    error::{CouchError, CouchResult, ErrorMessage},
    types::{
        design::DesignCreated,
        design_info::DesignInfo,
        document::{DocumentCreatedDetails, DocumentCreatedResponse, DocumentCreatedResult, DocumentId},
        find::{FindQuery, FindResult},
        index::{DatabaseIndexList, DeleteIndexResponse, IndexFields, IndexType},
        query::{QueriesCollection, QueriesParams, QueryParams},
        view::ViewCollection,
    },
};
use futures_core::Future;
use reqwest::StatusCode;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, from_value, json, to_string};
use std::{collections::HashMap, fmt::Debug, pin::Pin, sync::Arc};
use tokio::sync::mpsc::Sender;

trait CouchJsonExt {
    #[cfg(target_arch = "wasm32")]
    fn couch_json<T: DeserializeOwned>(self) -> Pin<Box<dyn Future<Output = Result<T, CouchError>>>>;
    #[cfg(not(target_arch = "wasm32"))]
    fn couch_json<T: DeserializeOwned>(self) -> Pin<Box<dyn Future<Output = Result<T, CouchError>> + Send>>;
}

impl CouchJsonExt for reqwest::Response {
    #[cfg(target_arch = "wasm32")]
    fn couch_json<T: DeserializeOwned>(self) -> Pin<Box<dyn Future<Output = Result<T, CouchError>>>> {
        let fut = async move {
            let x = self.json();

            match x.await {
                Ok(x) => Ok(x),
                Err(e) if e.is_decode() => Err(CouchError::InvalidJson(ErrorMessage {
                    message: e.to_string(),
                    upstream: Some(Arc::new(e)),
                })),
                Err(e) => Err(e.into()),
            }
        };

        Box::pin(fut)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn couch_json<T: DeserializeOwned>(self) -> Pin<Box<dyn Future<Output = Result<T, CouchError>> + Send>> {
        let fut = async move {
            let x = self.json();

            match x.await {
                Ok(x) => Ok(x),
                Err(e) if e.is_decode() => Err(CouchError::InvalidJson(ErrorMessage {
                    message: e.to_string(),
                    upstream: Some(Arc::new(e)),
                })),
                Err(e) => Err(e.into()),
            }
        };

        Box::pin(fut)
    }
}

/// Database operations on a `CouchDB` Database
/// (sometimes called Collection in other `NoSQL` flavors such as `MongoDB`).
#[derive(Debug, Clone)]
pub struct Database {
    client: Client,
    name: String,
}

impl Database {
    #[must_use]
    pub fn new(name: String, client: Client) -> Database {
        Database { client, name }
    }

    // convenience function to retrieve the name of the database
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    fn create_raw_path(&self, id: &str) -> String {
        format!("{}/{id}", self.name)
    }

    fn create_document_path(&self, id: &str) -> CouchResult<String> {
        validate_document_id(id)?;
        let encoded_id = encode_path_segment(id);
        Ok(format!("{}/{encoded_id}", self.name))
    }

    fn create_design_path(&self, id: &str) -> CouchResult<String> {
        validate_non_empty(id, "design name")?;
        let encoded_id = encode_path_segment(id);
        Ok(format!("{}/_design/{encoded_id}", self.name))
    }

    fn create_query_view_path(&self, design_id: &str, view_id: &str) -> CouchResult<String> {
        validate_non_empty(design_id, "design name")?;
        validate_non_empty(view_id, "view name")?;
        let encoded_design_id = encode_path_segment(design_id);
        let encoded_view_id = encode_path_segment(view_id);
        Ok(format!(
            "{}/_design/{encoded_design_id}/_view/{encoded_view_id}",
            self.name
        ))
    }

    fn create_execute_update_path(&self, design_id: &str, update_id: &str, document_id: &str) -> CouchResult<String> {
        validate_non_empty(design_id, "design name")?;
        validate_non_empty(update_id, "update name")?;
        validate_document_id(document_id)?;
        let encoded_design_id = encode_path_segment(design_id);
        let encoded_update_id = encode_path_segment(update_id);
        let encoded_document_id = encode_path_segment(document_id);
        Ok(format!(
            "{}/_design/{encoded_design_id}/_update/{encoded_update_id}/{encoded_document_id}",
            self.name,
        ))
    }

    fn create_compact_path(&self, design_name: &str) -> CouchResult<String> {
        validate_non_empty(design_name, "design name")?;
        let encoded_design_name = encode_path_segment(design_name);
        Ok(format!("{}/_compact/{encoded_design_name}", self.name))
    }

    /// Launches the compact process
    pub async fn compact(&self) -> bool {
        let mut path: String = self.name.clone();
        path.push_str("/_compact");

        let request = self.client.post(&path, String::new());
        is_accepted(request).await
    }

    /// Starts the compaction of all views
    pub async fn compact_views(&self) -> bool {
        let mut path: String = self.name.clone();
        path.push_str("/_view_cleanup");

        let request = self.client.post(&path, String::new());
        is_accepted(request).await
    }

    /// Starts the compaction of a given index
    pub async fn compact_index(&self, index: &str) -> bool {
        let Ok(path) = self.create_compact_path(index) else {
            return false;
        };
        let request = self.client.post(&path, String::new());
        is_accepted(request).await
    }

    /// Checks if a document ID exists.
    ///
    /// Empty ids and ids that start with `_` are treated as missing (`false`) without
    /// contacting the server. Design documents are not checked via this API — use the
    /// design-document helpers (for example [`Self::get_design_info`]) instead.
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
    ///     if db.exists("my_document").await {
    ///         println!("The document exists");
    ///     }
    ///
    ///     return Ok(());
    /// }
    /// ```
    pub async fn exists(&self, id: &str) -> bool {
        let Ok(path) = self.create_document_path(id) else {
            // Empty / illegal underscore ids never hit the network; treat as missing.
            return false;
        };
        let request = self.client.head(&path, None);
        is_ok(request).await
    }

    /// Convenience wrapper around `get::`<Value>(id)
    ///
    /// # Errors
    /// Returns a `CouchError` if the document does not exist or the request fails.
    pub async fn get_raw(&self, id: &str) -> CouchResult<Value> {
        self.get(id).await
    }

    /// Gets one document
    ///
    /// Usage:
    /// ```
    /// use couch_rs::types::find::FindQuery;
    /// use couch_rs::error::CouchResult;
    /// use serde_json::{from_value, to_value, Value};
    /// use couch_rs::types::document::DocumentId;
    /// use couch_rs::document::TypedCouchDocument;
    /// use couch_rs::CouchDocument;
    /// use serde::{Deserialize, Serialize};
    ///
    /// const TEST_DB: &str = "test_db";
    ///
    /// #[derive(Serialize, Deserialize, CouchDocument)]
    /// pub struct UserDetails {
    ///     #[serde(skip_serializing_if = "String::is_empty")]
    ///     pub _id: DocumentId,
    ///     #[serde(skip_serializing_if = "String::is_empty")]
    ///     pub _rev: String,
    ///     #[serde(rename = "firstName")]
    ///     pub first_name: Option<String>,
    ///     #[serde(rename = "lastName")]
    ///     pub last_name: String,
    /// }
    ///
    /// #[tokio::main]
    /// async fn main() -> CouchResult<()> {
    ///     let client = couch_rs::Client::new_local_test()?;
    ///     let db = client.db(TEST_DB).await?;
    ///
    ///     // before we can get the document, we need to create it first...
    ///     let seed_doc = UserDetails {
    ///         _id: "1234".to_string(),
    ///         _rev: "".to_string(),
    ///         first_name: None,
    ///         last_name: "Doe".to_string(),
    ///     };
    ///     let mut value = to_value(seed_doc)?;
    ///     db.create(&mut value).await?;
    ///
    ///     // now that the document is created, we can get it; typed:
    ///     let _user_details: UserDetails = db.get("1234").await?;
    ///
    ///     // now that the document is created, we can get it; or untyped:
    ///     let _raw_user: Value = db.get("1234").await?;
    ///
    ///     Ok(())
    /// }
    ///```
    ///
    /// # Errors
    /// Returns a `CouchError` if the document does not exist, cannot be deserialized, or the request fails.
    pub async fn get<T: TypedCouchDocument>(&self, id: &str) -> CouchResult<T> {
        let value: Value = self
            .client
            .get(&self.create_document_path(id)?, None)
            .send()
            .await?
            .error_for_status()?
            .couch_json()
            .await?;
        let id = get_mandatory_string_value(ID_FIELD, &value)?;
        let rev = get_mandatory_string_value(REV_FIELD, &value)?;
        let mut document: T = from_value(value)?;
        document.set_id(&id);
        document.set_rev(&rev);
        Ok(document)
    }

    /// Gets documents in bulk with provided IDs list
    ///
    /// # Errors
    /// Returns a `CouchError` if any document cannot be retrieved or deserialized, or if the request fails.
    pub async fn get_bulk<T: TypedCouchDocument>(&self, ids: Vec<DocumentId>) -> CouchResult<DocumentCollection<T>> {
        self.get_bulk_params(ids, None).await
    }

    /// Gets documents in bulk with provided IDs list, as raw Values
    ///
    /// # Errors
    /// Returns a `CouchError` if any document cannot be retrieved or the request fails.
    pub async fn get_bulk_raw(&self, ids: Vec<DocumentId>) -> CouchResult<DocumentCollection<Value>> {
        self.get_bulk_params(ids, None).await
    }

    /// Each time a document is stored or updated in `CouchDB`, the internal B-tree is updated.
    /// Bulk insertion provides efficiency gains in both storage space, and time,
    /// by consolidating many of the updates to intermediate B-tree nodes.
    ///
    /// See the documentation on how to use `bulk_docs` here: [db-bulk-docs](https://docs.couchdb.org/en/stable/api/database/bulk-api.html#db-bulk-docs)
    ///
    /// `raw_docs` is a vector of documents with or without an ID
    ///
    /// This endpoint can also be used to delete a set of documents by including "_deleted": true, in the document to be deleted.
    /// When deleting or updating, both _id and _rev are mandatory.
    ///
    /// Usage:
    /// ```
    /// use couch_rs::error::CouchResult;
    /// use serde_json::json;
    ///
    /// const TEST_DB: &str = "test_db";
    ///
    /// #[tokio::main]
    /// async fn main() -> CouchResult<()> {
    ///    let client = couch_rs::Client::new_local_test()?;
    ///    let db = client.db(TEST_DB).await?;
    ///
    ///    let _ndoc_result = db
    ///         .bulk_docs(&mut vec![
    ///             json!({"_id": "first", "thing": true}),
    ///             json!({"_id": "second", "thing": false}),
    ///         ]).await?;
    ///
    ///    return Ok(());
    /// }
    /// ```
    ///
    /// # Errors
    /// Returns a `CouchError` if the bulk operation fails, documents cannot be serialized, or the response size doesn't match the request.
    ///
    /// Document ids are sent in the JSON body (not as URL path segments), so underscore-prefixed
    /// `_id` values are not rejected by local path validation here. `CouchDB` will still reject
    /// illegal ids (for example with `illegal_docid`); use design-document APIs for `_design` /
    /// `_local` documents.
    pub async fn bulk_docs<T: TypedCouchDocument>(
        &self,
        raw_docs: &mut [T],
    ) -> CouchResult<Vec<DocumentCreatedResult>> {
        let upsert_values: Vec<_> = raw_docs
            .iter()
            .map(|doc| to_upsert_value(doc))
            .collect::<CouchResult<_>>()?;
        let docs_json = to_string(&upsert_values)?;
        let body = format!(r#"{{"docs":{docs_json} }}"#);
        let response = self
            .client
            .post(&self.create_raw_path("_bulk_docs"), body)
            .send()
            .await?;

        let data: Vec<DocumentCreatedResponse> = response.json().await?;

        if raw_docs.len() != data.len() {
            return Err(CouchError::new(
                format!(
                    "Unexpected size of response: {} given size of request: {}",
                    data.len(),
                    raw_docs.len()
                ),
                StatusCode::INTERNAL_SERVER_ERROR,
            ));
        }
        let result = raw_docs
            .iter_mut()
            .zip(data)
            .map(|(doc, response): (&mut T, DocumentCreatedResponse)| {
                let result: DocumentCreatedResult = response.into();
                match result {
                    Ok(r) => {
                        doc.set_id(r.id.as_str());
                        doc.set_rev(r.rev.as_str());
                        Ok(r)
                    }
                    Err(e) => Err(e),
                }
            })
            .collect();
        Ok(result)
    }

    /// Gets documents in bulk with provided IDs list, with added params. Params description can be found here:
    /// [_all_docs](https://docs.couchdb.org/en/latest/api/database/bulk-api.html?highlight=_all_docs)
    ///
    /// Usage:
    ///
    /// ```
    /// use couch_rs::types::find::FindQuery;
    /// use couch_rs::error::CouchResult;
    /// use serde_json::json;
    /// use serde_json::Value;
    ///
    /// const TEST_DB: &str = "test_db";
    ///
    /// #[tokio::main]
    /// async fn main() -> CouchResult<()> {
    ///     let client = couch_rs::Client::new_local_test()?;
    ///     let db = client.db(TEST_DB).await?;
    ///     let mut doc_1 = json!({
    ///                     "_id": "john",
    ///                     "first_name": "John",
    ///                     "last_name": "Doe"
    ///                 });
    ///
    ///     let mut doc_2 = json!({
    ///                     "_id": "jane",
    ///                     "first_name": "Jane",
    ///                     "last_name": "Doe"
    ///                 });
    ///
    ///     // Save these documents
    ///     db.save(&mut doc_1).await?;
    ///     db.save(&mut doc_2).await?;
    ///
    ///     // subsequent call updates the existing document
    ///     let docs = db.get_bulk_params::<Value>(vec!["john".to_string(), "jane".to_string()], None).await?;
    ///
    ///     // verify that we received the 2 documents
    ///     assert_eq!(docs.rows.len(), 2);
    ///     Ok(())
    /// }
    /// ```
    ///
    /// # Errors
    /// Returns a `CouchError` if the request fails, documents cannot be deserialized, or query parameters are invalid.
    pub async fn get_bulk_params<T: TypedCouchDocument>(
        &self,
        ids: Vec<DocumentId>,
        params: Option<QueryParams<DocumentId>>,
    ) -> CouchResult<DocumentCollection<T>> {
        let mut options = params.unwrap_or_default();

        options.include_docs = Some(true);
        options.keys = ids;

        let response = self
            .client
            .post(&self.create_raw_path("_all_docs"), to_string(&options)?)
            .send()
            .await?
            .error_for_status()?;

        Ok(DocumentCollection::new(response.couch_json().await?))
    }

    /// Gets all the documents in database
    ///
    /// # Errors
    /// Returns a `CouchError` if the request fails or documents cannot be deserialized.
    pub async fn get_all<T: TypedCouchDocument>(&self) -> CouchResult<DocumentCollection<T>> {
        self.get_all_params(None).await
    }

    /// Gets all the documents in database as raw Values
    ///
    /// # Errors
    /// Returns a `CouchError` if the request fails.
    pub async fn get_all_raw(&self) -> CouchResult<DocumentCollection<Value>> {
        self.get_all_params(None).await
    }

    /// Gets all documents in the database, using bookmarks to iterate through all the documents.
    /// Results are returned through an mpcs channel for async processing. Use this for very large
    /// databases only. Batch size can be requested. A value of 0, means the default `batch_size` of
    /// 1000 is used. `max_results` of 0 means all documents will be returned. A given `max_results` is
    /// always rounded *up* to the nearest multiplication of `batch_size`.
    /// This operation is identical to `find_batched(FindQuery::find_all()`, tx, `batch_size`, `max_results`)
    ///
    /// Check out the `async_batch_read` example for usage details
    ///
    /// # Errors
    /// Returns a `CouchError` if the request fails, documents cannot be deserialized, or communication through the channel fails.
    pub async fn get_all_batched<T: TypedCouchDocument>(
        &self,
        tx: Sender<DocumentCollection<T>>,
        batch_size: u64,
        max_results: u64,
    ) -> CouchResult<u64> {
        let query = FindQuery::find_all();
        self.find_batched(query, tx, batch_size, max_results).await
    }

    /// Finds documents in the database, using bookmarks to iterate through all the documents.
    /// Results are returned through an mpcs channel for async processing. Use this for very large
    /// databases only. Batch size can be requested. A value of 0, means the default `batch_size` of
    /// 1000 is used. `max_results` of 0 means all documents will be returned. A given `max_results` is
    /// always rounded *up* to the nearest multiplication of `batch_size`.
    ///
    /// Check out the `async_batch_read` example for usage details
    ///
    /// # Errors
    /// Returns a `CouchError` if the request fails, documents cannot be deserialized, or communication through the channel fails.
    pub async fn find_batched<T: TypedCouchDocument>(
        &self,
        mut query: FindQuery,
        tx: Sender<DocumentCollection<T>>,
        batch_size: u64,
        max_results: u64,
    ) -> CouchResult<u64> {
        let mut bookmark = None;
        let limit = if batch_size > 0 { batch_size } else { 1000 };

        let mut results: u64 = 0;
        query.limit = Some(limit);

        let maybe_err = loop {
            let mut segment_query = query.clone();
            segment_query.bookmark.clone_from(&bookmark);
            let all_docs = match self.find(&segment_query).await {
                Ok(docs) => docs,
                Err(err) => break Some(err),
            };

            if all_docs.total_rows == 0 {
                // no more rows
                break None;
            }

            if all_docs.bookmark.is_some() && all_docs.bookmark != bookmark {
                bookmark.replace(all_docs.bookmark.clone().unwrap_or_default());
            } else {
                // no bookmark, break the query loop
                break None;
            }

            results += u64::from(all_docs.total_rows);

            if let Err(_err) = tx.send(all_docs).await {
                break None;
            }

            if max_results > 0 && results >= max_results {
                break None;
            }
        };

        if let Some(err) = maybe_err {
            Err(err)
        } else {
            Ok(results)
        }
    }

    /// Executes multiple specified built-in view queries of all documents in this database.
    /// This enables you to request multiple queries in a single request, in place of multiple POST /{db}/_`all_docs` requests.
    /// [More information](https://docs.couchdb.org/en/stable/api/database/bulk-api.html#sending-multiple-queries-to-a-database)
    /// Parameters description can be found [here](https://docs.couchdb.org/en/latest/api/ddoc/views.html#api-ddoc-view)
    ///
    /// Usage:
    /// ```
    /// use couch_rs::types::find::FindQuery;
    /// use couch_rs::types::query::{QueryParams, QueriesParams};
    /// use couch_rs::error::CouchResult;
    /// use serde_json::{json, Value};
    ///
    /// const TEST_DB: &str = "vehicles";
    ///
    /// #[tokio::main]
    /// async fn main() -> CouchResult<()> {
    ///     let client = couch_rs::Client::new_local_test()?;
    ///     let db = client.db(TEST_DB).await?;
    ///
    ///     // imagine we have a database (e.g. vehicles) with multiple documents of different types; e.g. cars, planes and boats
    ///     // document IDs have been generated taking this into account, so cars have IDs starting with "car:",
    ///     // planes have IDs starting with "plane:", and boats have IDs starting with "boat:"
    ///     //
    ///     // let's query for all cars and all boats, sending just 1 request
    ///     let mut cars = QueryParams::default();
    ///     cars.start_key = Some("car".to_string());
    ///     cars.end_key = Some("car:\u{fff0}".to_string());
    ///
    ///     let mut boats = QueryParams::default();
    ///     boats.start_key = Some("boat".to_string());
    ///     boats.end_key = Some("boat:\u{fff0}".to_string());
    ///
    ///     let mut collections = db.query_many_all_docs(QueriesParams::new(vec![cars, boats])).await?;
    ///     println!("Succeeded querying for cars and boats");
    ///     let mut collections = collections.iter_mut();
    ///     let car_collection = collections.next().unwrap();
    ///     println!("Retrieved cars {:?}", car_collection);
    ///     let boat_collection = collections.next().unwrap();
    ///     println!("Retrieved boats {:?}", boat_collection);
    ///
    ///     Ok(())
    /// }
    /// ```
    ///
    /// # Errors
    /// Returns a `CouchError` if the request fails or results cannot be deserialized.
    pub async fn query_many_all_docs(
        &self,
        queries: QueriesParams,
    ) -> CouchResult<Vec<ViewCollection<Value, Value, Value>>> {
        self.query_view_many(&self.create_raw_path("_all_docs/queries"), queries)
            .await
    }

    /// Executes multiple queries against a view.
    ///
    /// # Errors
    /// Returns a `CouchError` if the request fails or results cannot be deserialized.
    pub async fn query_many(
        &self,
        design_name: &str,
        view_name: &str,
        queries: QueriesParams,
    ) -> CouchResult<Vec<ViewCollection<Value, Value, Value>>> {
        self.query_view_many(&self.create_query_view_path(design_name, view_name)?, queries)
            .await
    }

    async fn query_view_many(
        &self,
        view_path: &str,
        queries: QueriesParams,
    ) -> CouchResult<Vec<ViewCollection<Value, Value, Value>>> {
        // we use POST here, because this allows for a larger set of keys to be provided, compared
        // to a GET call. It provides the same functionality
        let response = self
            .client
            .post(view_path, js!(&queries))
            .send()
            .await?
            .error_for_status()?;

        let results: QueriesCollection<Value, Value, Value> = response.json().await?;
        Ok(results.results)
    }

    /// Gets all documents with parameters, as raw Values
    ///
    /// # Errors
    /// Returns a `CouchError` if the request fails or query parameters are invalid.
    pub async fn get_all_params_raw(
        &self,
        params: Option<QueryParams<DocumentId>>,
    ) -> CouchResult<DocumentCollection<Value>> {
        self.get_all_params(params).await
    }

    /// Gets all the documents in database, with applied parameters.
    /// Parameters description can be found here: [api-ddoc-view](https://docs.couchdb.org/en/latest/api/ddoc/views.html#api-ddoc-view)
    ///
    /// # Errors
    /// Returns a `CouchError` if the request fails, documents cannot be deserialized, or query parameters are invalid.
    pub async fn get_all_params<T: TypedCouchDocument>(
        &self,
        params: Option<QueryParams<DocumentId>>,
    ) -> CouchResult<DocumentCollection<T>> {
        let mut options = params.unwrap_or_default();

        options.include_docs = Some(true);

        // we use POST here, because this allows for a larger set of keys to be provided, compared
        // to a GET call. It provides the same functionality
        let response = self
            .client
            .post(&self.create_raw_path("_all_docs"), js!(&options))
            .send()
            .await?
            .error_for_status()?;

        Ok(DocumentCollection::new(response.couch_json().await?))
    }

    /// Finds a document in the database through a Mango query as raw Values.
    /// Convenience function for `find::`<Value>(query)
    ///
    /// Usage:
    /// ```
    /// use couch_rs::types::find::FindQuery;
    /// use couch_rs::error::CouchResult;
    /// use serde_json::Value;
    ///
    /// const TEST_DB: &str = "test_db";
    ///
    /// #[tokio::main]
    /// async fn main() -> CouchResult<()> {
    ///     let client = couch_rs::Client::new_local_test()?;
    ///     let db = client.db(TEST_DB).await?;
    ///     let find_all = FindQuery::find_all();
    ///     let docs = db.find_raw(&find_all).await?;
    ///     Ok(())
    /// }
    /// ```
    ///
    /// # Errors
    /// Returns a `CouchError` if the query fails or documents cannot be deserialized.
    pub async fn find_raw(&self, query: &FindQuery) -> CouchResult<DocumentCollection<Value>> {
        self.find(query).await
    }

    /// Finds a document in the database through a Mango query.
    ///
    /// Usage:
    /// ```
    /// use couch_rs::types::find::FindQuery;
    /// use couch_rs::error::CouchResult;
    /// use serde_json::Value;
    /// use couch_rs::document::TypedCouchDocument;
    /// use couch_rs::types::document::DocumentId;
    /// use couch_rs::CouchDocument;
    /// use couch_rs::document::DocumentCollection;
    /// use serde::{Deserialize, Serialize};
    ///
    /// const TEST_DB: &str = "user_db";
    ///
    /// #[derive(Serialize, Deserialize, CouchDocument, Default, Debug)]
    /// pub struct TestDoc {
    ///     #[serde(skip_serializing_if = "String::is_empty")]
    ///     pub _id: DocumentId,
    ///     #[serde(skip_serializing_if = "String::is_empty")]
    ///     pub _rev: String,
    ///     pub first_name: String,
    ///     pub last_name: String,
    /// }
    ///
    /// #[tokio::main]
    /// async fn main() -> CouchResult<()> {
    ///     let client = couch_rs::Client::new_local_test()?;
    ///     let db = client.db(TEST_DB).await?;
    ///     let find_all = FindQuery::find_all();
    ///     let docs: DocumentCollection<TestDoc> = db.find(&find_all).await?;
    ///     Ok(())
    /// }
    /// ```
    ///
    /// # Errors
    /// Returns a `CouchError` if the query fails, documents cannot be deserialized, or the query is invalid.
    pub async fn find<T: TypedCouchDocument>(&self, query: &FindQuery) -> CouchResult<DocumentCollection<T>> {
        let path = self.create_raw_path("_find");
        let response = self.client.post(&path, js!(query)).send().await?;
        let status = response.status();
        let data: FindResult<T> = response.couch_json().await?;

        if let Some(doc_val) = data.docs {
            let documents: Vec<T> = doc_val
                .into_iter()
                .filter(|d| {
                    // Remove _design documents
                    let id: String = d.get_id().into_owned();
                    !id.starts_with('_')
                })
                .collect();

            let mut bookmark = None;
            let returned_bookmark = data.bookmark.unwrap_or_default();

            if returned_bookmark != "nil" && !returned_bookmark.is_empty() {
                // a valid bookmark has been returned
                bookmark.replace(returned_bookmark);
            }

            Ok(DocumentCollection::new_from_documents(documents, bookmark))
        } else if let Some(err) = data.error {
            Err(CouchError::new(err, status))
        } else {
            Ok(DocumentCollection::default())
        }
    }

    /// Saves a document to `CouchDB`. When the provided document includes both an `_id` and a `_rev`
    /// `CouchDB` will attempt to update the document. When only an `_id` is provided, the `save`
    /// method behaves like `create` and will attempt to create the document.
    ///
    /// Usage:
    /// ```
    /// use couch_rs::types::find::FindQuery;
    /// use couch_rs::error::CouchResult;
    /// use serde_json::{from_value, to_value};
    /// use couch_rs::types::document::DocumentId;
    /// use couch_rs::document::TypedCouchDocument;
    /// use couch_rs::CouchDocument;
    /// use serde::{Deserialize, Serialize};
    ///
    /// const TEST_DB: &str = "test_db";
    ///
    /// #[derive(Serialize, Deserialize, CouchDocument)]
    /// pub struct UserDetails {
    ///     #[serde(skip_serializing_if = "String::is_empty")]
    ///     pub _id: DocumentId,
    ///     #[serde(skip_serializing_if = "String::is_empty")]
    ///     pub _rev: String,
    ///     #[serde(rename = "firstName")]
    ///     pub first_name: Option<String>,
    ///     #[serde(rename = "lastName")]
    ///     pub last_name: String,
    /// }
    ///
    /// #[tokio::main]
    /// async fn main() -> CouchResult<()> {
    ///     let client = couch_rs::Client::new_local_test()?;
    ///     let db = client.db(TEST_DB).await?;
    ///
    ///     // before we can get the document, we need to create it first...
    ///     let seed_doc = UserDetails {
    ///         _id: "123".to_string(),
    ///         _rev: "".to_string(),
    ///         first_name: None,
    ///         last_name: "Doe".to_string(),
    ///     };
    ///     let mut value = to_value(seed_doc)?;
    ///     db.create(&mut value).await?;
    ///
    ///     // now that the document is created, we can get it, update it, and save it...
    ///     let mut user_details: UserDetails = db.get("123").await?;
    ///     user_details.first_name = Some("John".to_string());
    ///
    ///     db.save(&mut user_details).await?;
    ///     Ok(())
    /// }
    ///```
    ///
    /// # Errors
    /// Returns a `CouchError` if the document cannot be serialized, the save operation fails, or the document revision conflicts.
    pub async fn save<T: TypedCouchDocument>(&self, doc: &mut T) -> DocumentCreatedResult {
        let id = doc.get_id().to_string();
        let body = to_string(&doc)?;
        let response = self.client.put(&self.create_document_path(&id)?, body).send().await?;
        let status = response.status();
        let data: DocumentCreatedResponse = response.json().await?;

        if let (Some(true), Some(id), Some(rev)) = (data.ok, data.id, data.rev) {
            doc.set_id(&id);
            doc.set_rev(&rev);
            Ok(DocumentCreatedDetails { id, rev })
        } else {
            let err = data.error.unwrap_or_else(|| s!("unspecified error"));
            Err(CouchError::new(err, status))
        }
    }

    /// Creates a document from a raw JSON document Value.
    /// Usage:
    ///
    /// ```
    /// use couch_rs::types::find::FindQuery;
    /// use couch_rs::error::CouchResult;
    /// use serde_json::json;
    /// use couch_rs::document::TypedCouchDocument;
    ///
    /// const TEST_DB: &str = "test_db";
    ///
    /// #[tokio::main]
    /// async fn main() -> CouchResult<()> {
    /// let client = couch_rs::Client::new_local_test()?;
    ///     let db = client.db(TEST_DB).await?;
    ///     let mut doc = json!({
    ///                     "first_name": "John",
    ///                     "last_name": "Doe"
    ///                 });
    ///
    ///     let details = db.create(&mut doc).await?;
    ///
    ///     // verify that this is the 1st revision of the document
    ///     assert!(details.rev.starts_with('1'));
    ///     Ok(())
    /// }
    /// ```
    ///
    /// # Errors
    /// Returns a `CouchError` if the document cannot be serialized, the creation fails, or the response is invalid.
    ///
    /// Unlike path-based APIs ([`Self::get`], [`Self::save`], [`Self::exists`], …), `create` posts the
    /// document to `/{db}` and puts `_id` in the JSON body. Local path validation therefore does not
    /// run on `_id` here: an underscore-prefixed id is forwarded to `CouchDB`, which rejects illegal
    /// ids itself. Prefer design-document helpers for `_design` / `_local` documents.
    pub async fn create<T: TypedCouchDocument>(&self, doc: &mut T) -> DocumentCreatedResult {
        let value = to_create_value(doc)?;
        let response = self.client.post(&self.name, to_string(&value)?).send().await?;

        let status = response.status();
        let data: DocumentCreatedResponse = response.json().await?;

        if let Some(true) = data.ok {
            let id = data.id.ok_or_else(|| CouchError::new(s!("invalid id"), status))?;
            let rev = data.rev.ok_or_else(|| CouchError::new(s!("invalid rev"), status))?;

            doc.set_id(&id);
            doc.set_rev(&rev);
            Ok(DocumentCreatedDetails { id, rev })
        } else {
            let err = data.error.unwrap_or_else(|| s!("unspecified error"));
            Err(CouchError::new(err, status))
        }
    }

    /// The upsert function combines a `get` with a `save` function. If the document with the
    /// provided `_id` can be found it will be merged with the provided Document's value, otherwise
    /// the document will be created.
    /// This operation always performs a `get`, so if you have a documents `_rev` using a `save` is
    /// quicker. Same is true when you know a document does *not* exist.
    ///
    /// Usage:
    ///
    /// ```
    /// use couch_rs::types::find::FindQuery;
    /// use couch_rs::error::CouchResult;
    /// use couch_rs::document::TypedCouchDocument;
    /// use serde_json::json;
    ///
    /// const TEST_DB: &str = "test_db";
    ///
    /// #[tokio::main]
    /// async fn main() -> CouchResult<()> {
    ///     let client = couch_rs::Client::new_local_test()?;
    ///     let db = client.db(TEST_DB).await?;
    ///     let mut doc = json!({
    ///                     "_id": "doe",
    ///                     "first_name": "John",
    ///                     "last_name": "Doe"
    ///                 });
    ///
    ///     // initial call creates the document
    ///     db.upsert(&mut doc).await?;
    ///
    ///     // subsequent call updates the existing document
    ///     let details = db.upsert(&mut doc).await?;
    ///
    ///     // verify that this is the 2nd revision of the document
    ///     assert!(details.rev.starts_with('2'));
    ///     Ok(())
    /// }
    /// ```
    ///
    /// # Errors
    /// Returns a `CouchError` if the document cannot be retrieved, serialized, or the upsert operation fails.
    pub async fn upsert<T: TypedCouchDocument>(&self, doc: &mut T) -> DocumentCreatedResult {
        let id = doc.get_id();

        match self.get::<T>(&id).await {
            Ok(current_doc) => {
                doc.set_rev(&current_doc.get_rev());
                self.save(doc).await
            }
            Err(err) => {
                if err.is_not_found() {
                    // document does not yet exist
                    self.save(doc).await
                } else {
                    Err(err)
                }
            }
        }
    }

    /// Bulk upsert a list of documents.
    ///
    /// This will first fetch the latest rev for each document that does not have a rev set. It
    /// will then insert all documents into the database.
    ///
    /// # Errors
    /// Returns a `CouchError` if any document cannot be retrieved, the bulk operation fails, or response data is inconsistent.
    pub async fn bulk_upsert<T: TypedCouchDocument>(&self, docs: &mut [T]) -> CouchResult<Vec<DocumentCreatedResult>> {
        // First collect all docs that do not have a rev set.
        let mut docs_without_rev = vec![];
        for (i, doc) in docs.iter().enumerate() {
            if doc.get_rev().is_empty() && !doc.get_id().is_empty() {
                docs_without_rev.push((doc.get_id().to_string(), i));
            }
        }

        // Fetch the latest rev for the docs that do not have a rev set.
        let ids_without_rev: Vec<String> = docs_without_rev.iter().map(|(id, _)| id.clone()).collect();
        let bulk_get = self.get_bulk::<Value>(ids_without_rev).await?;
        for (req_idx, (sent_id, doc_idx)) in docs_without_rev.iter().enumerate() {
            let result = bulk_get.get_data().get(req_idx);
            let rev = match result {
                Some(doc) if doc.get_id().as_ref() == sent_id => doc.get_rev().to_string(),
                _ => {
                    return Err(CouchError::new(
                        "Response does not match request".to_string(),
                        StatusCode::INTERNAL_SERVER_ERROR,
                    ));
                }
            };

            if let Some(docs) = docs.get_mut(*doc_idx) {
                docs.set_rev(&rev);
            } else {
                // todo: do we need a warning here?
            }
        }

        // Bulk insert the docs, this also updates the revs.
        let res = self.bulk_docs(docs).await?;
        Ok(res)
    }

    /// Creates a design with one of more view documents.
    ///
    /// Usage:
    /// ```
    /// use couch_rs::types::view::{CouchFunc, CouchViews};
    /// use couch_rs::error::CouchResult;
    ///
    /// const TEST_DB: &str = "test_db";
    ///
    /// #[tokio::main]
    /// async fn main() -> CouchResult<()> {
    ///     let client = couch_rs::Client::new_local_test()?;
    ///     let db = client.db(TEST_DB).await?;
    ///
    ///     let couch_func = CouchFunc {
    ///             map: "function (doc) { if (doc.funny == true) { emit(doc._id, doc.funny); } }".to_string(),
    ///             reduce: None,
    ///     };
    ///
    ///     let couch_views = CouchViews::new("clip_view", couch_func);
    ///     db.create_view("clip_design", couch_views).await?;
    ///     Ok(())
    /// }
    /// ```
    ///
    /// # Errors
    /// Returns a `CouchError` if the design document cannot be created or the request fails.
    pub async fn create_view<T: Into<Value>>(&self, design_name: &str, views: T) -> CouchResult<DesignCreated> {
        let doc: Value = views.into();
        let response = self
            .client
            .put(&self.create_design_path(design_name)?, to_string(&doc)?)
            .send()
            .await?;

        let response_status = response.status();
        let result: DesignCreated = response.json().await?;

        if response_status.is_success() {
            Ok(result)
        } else {
            let error_msg = result.error.unwrap_or_else(|| s!("unspecified error"));
            Err(CouchError::new_with_id(result.id, error_msg, response_status))
        }
    }

    /// Executes a query against a view, returning untyped Values
    ///
    /// # Errors
    /// Returns a `CouchError` if the query fails or results cannot be deserialized.
    pub async fn query_raw(
        &self,
        design_name: &str,
        view_name: &str,
        options: Option<QueryParams<Value>>,
    ) -> CouchResult<ViewCollection<Value, Value, Value>> {
        self.query(design_name, view_name, options).await
    }

    /// Executes a query against a view.
    /// Make sure the types you use for K, V and T represent the structures the query will return.
    /// For example, if a query can return a `null` value, but the type used for `query()` is <K:String, V:String, T:TypedCouchDocument>
    /// the couchdb query will succeed but deserialising the overall result will fail ('null' cannot be deserialized to String).
    /// In such case, you can use `serde::Value` since it can hold both 'null' and String.
    ///
    /// Usage:
    /// ```
    /// use couch_rs::error::CouchResult;
    /// use couch_rs::types::view::RawViewCollection;
    /// use couch_rs::types::view::{CouchFunc, CouchViews};
    /// use serde_json::json;
    ///
    /// const TEST_DB: &str = "view_db";
    ///
    /// #[tokio::main]
    /// async fn main() -> CouchResult<()> {
    ///     let client = couch_rs::Client::new_local_test()?;
    ///     let db = client.db(TEST_DB).await?;
    ///
    ///     let mut doc = json!({
    ///                     "_id": "jdoe",
    ///                     "first_name": "John",
    ///                     "last_name": "Doe",
    ///                     "funny": true
    ///                 });
    ///
    ///     db.create(&mut doc).await?;
    ///
    ///     let couch_func = CouchFunc {
    ///             map: "function (doc) { if (doc.funny == true) { emit(doc._id, doc.funny); } }".to_string(),
    ///             reduce: None,
    ///     };
    ///
    ///     let couch_views = CouchViews::new("funny_guys", couch_func);
    ///     db.create_view("test_design", couch_views).await?;
    ///     let result: RawViewCollection<String, bool> = db.query("test_design", "funny_guys", None).await?;
    ///
    ///     println!("Funny guys:");
    ///     for item in result.rows.into_iter() {
    ///         let id = item.key;
    ///         let is_funny = item.value;
    ///         println!("{} is funny: {}", id, is_funny);
    ///     }
    ///     Ok(())
    /// }
    /// ```
    ///
    /// # Errors
    /// Returns a `CouchError` if the query fails, parameters are invalid, or results cannot be deserialized.
    pub async fn query<
        K: Serialize + DeserializeOwned + PartialEq + Debug + Clone,
        V: DeserializeOwned,
        T: TypedCouchDocument,
    >(
        &self,
        design_name: &str,
        view_name: &str,
        mut options: Option<QueryParams<K>>,
    ) -> CouchResult<ViewCollection<K, V, T>> {
        if options.is_none() {
            options = Some(QueryParams::default());
        }

        self.client
            .post(&self.create_query_view_path(design_name, view_name)?, js!(&options))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
            .map_err(CouchError::from)
    }

    /// Executes an update function.
    ///
    /// # Errors
    /// Returns a `CouchError` if the update function fails or the request is invalid.
    pub async fn execute_update(
        &self,
        design_id: &str,
        name: &str,
        document_id: &str,
        body: Option<Value>,
    ) -> CouchResult<String> {
        let body = match body {
            Some(v) => to_string(&v)?,
            None => String::default(),
        };

        self.client
            .put(&self.create_execute_update_path(design_id, name, document_id)?, body)
            .send()
            .await?
            .error_for_status()?
            .text()
            .await
            .map_err(CouchError::from)
    }

    /// Removes a document from the database. Returns success in a `bool`
    /// Usage:
    /// ```
    /// use couch_rs::types::find::FindQuery;
    /// use serde_json::{from_value, to_value, Value};
    /// use couch_rs::types::document::DocumentId;
    /// use couch_rs::error::CouchResult;
    ///
    /// const TEST_DB: &str = "test_db";
    ///
    /// #[tokio::main]
    /// async fn main() -> CouchResult<()> {
    ///     let client = couch_rs::Client::new_local_test()?;
    ///     let db = client.db(TEST_DB).await?;
    ///
    ///     // first we need to get the document, because we need both the _id and _rev in order
    ///     // to delete
    ///     if let Some(doc) = db.get::<Value>("123").await.ok() {
    ///         db.remove(&doc).await;
    ///     }
    ///
    ///     Ok(())
    /// }
    ///```
    ///
    /// # Errors
    /// Returns a `CouchError` if the document cannot be deleted or the request fails.
    pub async fn remove<T: TypedCouchDocument>(&self, doc: &T) -> CouchResult<()> {
        let mut h = HashMap::new();
        h.insert(s!("rev"), doc.get_rev().into_owned());

        let request = self.client.delete(&self.create_document_path(&doc.get_id())?, Some(&h));
        match request.send().await.and_then(reqwest::Response::error_for_status) {
            Ok(_) => Ok(()),
            Err(e) => {
                let id: String = doc.get_id().into();
                Err(CouchError::new_with_id(
                    Some(id),
                    "Failed to delete document".to_string(),
                    e.status().unwrap_or(StatusCode::BAD_REQUEST),
                ))
            }
        }
    }

    /// Inserts an index on a database, using the `_index` endpoint.
    ///
    /// Arguments to this function include name, index specification, index type, and the
    /// design document to which the index will be written. See [CouchDB docs](https://docs.couchdb.org/en/latest/api/database/find.html#db-index)
    /// for more explanation on parameters for indices. The `index_type` and design doc
    /// fields are optional.
    ///
    /// Indexes do not have unique names, so no index can be "edited". If `insert_index` is called
    /// where there is an existing index with the same name but a different definition, then
    /// a new index is created and the [`DesignCreated`] return value's result field will be "exists".
    /// If `insert_index` is called where there is an existing index with
    /// both the same name and same definition, no new index is created, and the [`DesignCreated`]
    /// return value's result field will be "created".
    /// Usage:
    /// ```rust
    /// use couch_rs::error::CouchResult;
    /// use couch_rs::types::{find::SortSpec, index::{Index, IndexFields}};
    ///
    /// const TEST_DB: &str = "test_db";
    ///
    /// #[tokio::main]
    /// async fn main() -> CouchResult<()> {
    ///     let client = couch_rs::Client::new_local_test()?;
    ///     let db = client.db(TEST_DB).await?;
    ///
    ///     let index_name = "name";
    ///     let index_def = IndexFields {
    ///         fields: vec!{
    ///             SortSpec::Simple("lastname".to_string()),
    ///             SortSpec::Simple("firstname".to_string()),
    ///         }
    ///     };
    ///
    ///     match db.insert_index(index_name, index_def, None, None).await {
    ///         Ok(doc_created) => match doc_created.result {
    ///             // Expected value of 'r' is 'created' if the index did not previously exist or
    ///             // "exists" otherwise.
    ///             Some(r) => println!("Index {} {}", index_name, r),  
    ///             // This shold not happen!
    ///             None => println!("Index {} validated", index_name),
    ///         },
    ///         Err(e) => {
    ///             println!("Unable to validate index {}: {}", index_name, e);
    ///         }
    ///     };
    ///
    ///     Ok(())
    /// }
    /// ```
    ///
    /// # Panics
    /// When the internal json! macro fails to create a json object. Not expected to happen.
    ///
    /// # Errors
    /// Returns a `CouchError` if the index cannot be created or the request fails.
    pub async fn insert_index(
        &self,
        name: &str,
        def: IndexFields,
        index_type: Option<IndexType>,
        ddoc: Option<DocumentId>,
    ) -> CouchResult<DesignCreated> {
        let mut base_body = json!({
            "name": name,
            "index": def
        });
        let body = base_body.as_object_mut().expect("failed to get object for index body");

        // add index type if it is not None
        if let Some(t) = index_type {
            body.insert("type".to_string(), Value::String(t.to_string()));
        }

        // add ddoc if it is not None
        if let Some(d) = ddoc {
            body.insert("ddoc".to_string(), Value::String(d));
        }

        let response = self
            .client
            .post(&self.create_raw_path("_index"), js!(Value::Object(body.clone())))
            .send()
            .await?;

        let status = response.status();
        let data: DesignCreated = response.json().await?;

        if let Some(err) = data.error {
            Err(CouchError::new(err, status))
        } else {
            Ok(data)
        }
    }

    /// Reads the database's indexes and returns them
    ///
    /// # Errors
    /// Returns a `CouchError` if the request fails or the response cannot be deserialized.
    pub async fn read_indexes(&self) -> CouchResult<DatabaseIndexList> {
        self.client
            .get(&self.create_raw_path("_index"), None)
            .send()
            .await?
            .json()
            .await
            .map_err(CouchError::from)
    }

    /// Deletes a db index. Returns true if successful, false otherwise.
    ///
    /// # Errors
    /// Returns a `CouchError` if the request fails or the response cannot be deserialized.
    pub async fn delete_index(&self, ddoc: DocumentId, name: String) -> CouchResult<bool> {
        validate_non_empty(&ddoc, "index design document")?;
        validate_non_empty(&name, "index name")?;
        let encoded_ddoc = encode_path_segment(&ddoc);
        let encoded_name = encode_path_segment(&name);
        let uri = format!("_index/{encoded_ddoc}/json/{encoded_name}");

        match self
            .client
            .delete(&self.create_raw_path(&uri), None)
            .send()
            .await?
            .json::<DeleteIndexResponse>()
            .await
            .map_err(CouchError::from)
        {
            Ok(d) => Ok(d.ok),
            Err(e) => Err(e),
        }
    }

    /// Method to ensure an index is created on the database with the following
    /// spec. Returns `true` when we created a new one, or `false` when the
    /// index was already existing.
    ///
    /// # Errors
    /// Returns a `CouchError` if the index cannot be created or the response is invalid.
    #[deprecated(since = "0.9.1", note = "please use `insert_index` instead")]
    pub async fn ensure_index(&self, name: &str, spec: IndexFields) -> CouchResult<bool> {
        let result: DesignCreated = self.insert_index(name, spec, None, None).await?;
        let Some(r) = result.result else {
            return Err(CouchError::new_with_id(
                result.id,
                "DesignCreated did not return 'result' field as expected".to_string(),
                StatusCode::INTERNAL_SERVER_ERROR,
            ));
        };

        if r == "created" { Ok(true) } else { Ok(false) }
    }

    /// A streaming handler for the `CouchDB` `_changes` endpoint.
    ///
    /// See the [CouchDB docs](https://docs.couchdb.org/en/stable/api/database/changes.html)
    /// for details on the semantics.
    ///
    /// It can return all changes from a `seq` string, and can optionally run in infinite (live)
    /// mode.
    #[must_use]
    pub fn changes(&self, last_seq: Option<Value>) -> ChangesStream {
        ChangesStream::new(self.client.clone(), self.name.clone(), last_seq)
    }

    /// Get information about the specified design document, including the index, index size and current status of the
    /// design document and associated index information.
    ///
    /// See the [CouchDB docs](https://docs.couchdb.org/en/stable/api/ddoc/common.html#db-design-ddoc-info)
    /// for more information.
    ///
    /// # Errors
    /// Returns a `CouchError` if the request fails or the response cannot be deserialized.
    pub async fn get_design_info(&self, design_name: &str) -> CouchResult<DesignInfo> {
        let design_path = self.create_design_path(design_name)?;
        let uri = format!("{design_path}/_info");
        self.client
            .get(&uri, None)
            .send()
            .await?
            .json::<DesignInfo>()
            .await
            .map_err(CouchError::from)
    }
}

fn get_mandatory_string_value(key: &str, value: &Value) -> CouchResult<String> {
    let id = if let Some(Value::String(id)) = value.get(key) {
        id.to_owned()
    } else {
        return Err(CouchError::new(
            format!("No {key} found in returned data: {value:?}"),
            StatusCode::INTERNAL_SERVER_ERROR,
        ));
    };
    Ok(id)
}

fn to_create_value(doc: &impl TypedCouchDocument) -> CouchResult<serde_json::Map<String, Value>> {
    let mut value = get_value_map(doc)?;
    set_if_not_empty(ID_FIELD, doc.get_id().as_ref(), &mut value);
    value.remove(REV_FIELD);
    Ok(value)
}

fn to_upsert_value(doc: &impl TypedCouchDocument) -> CouchResult<serde_json::Map<String, Value>> {
    let mut value = get_value_map(doc)?;
    set_if_not_empty(ID_FIELD, doc.get_id().as_ref(), &mut value);
    set_if_not_empty(REV_FIELD, doc.get_rev().as_ref(), &mut value);
    Ok(value)
}

fn get_value_map(doc: &impl TypedCouchDocument) -> CouchResult<serde_json::Map<String, Value>> {
    let value = serde_json::to_value(doc)?;
    let Value::Object(value) = value else {
        return Err(CouchError::new(
            s!("invalid document type, expected something that deserializes as json object"),
            StatusCode::INTERNAL_SERVER_ERROR,
        ));
    };
    Ok(value)
}

fn set_if_not_empty(field_name: &str, field_value: &str, value: &mut serde_json::Map<String, Value>) {
    if field_value.is_empty() {
        value.remove(field_name);
    } else {
        value.insert(field_name.to_string(), json!(field_value));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document_id::{encode_path_segment, validate_document_id};
    use http::response::Builder;
    use reqwest::{Response, ResponseBuilderExt, Url};
    use serde_json::Value;

    #[test]
    fn test_document_paths() {
        let client = Client::new_local_test().unwrap();
        let db = Database::new("testdb".to_string(), client);
        let p = db.create_raw_path("123");
        assert_eq!(p, "testdb/123");
        let p = db.create_document_path("1+3").unwrap();
        let encoded_id = encode_path_segment("1+3");
        assert_eq!(p, format!("testdb/{encoded_id}"));
        let p = db.create_design_path("view1").unwrap();
        assert_eq!(p, "testdb/_design/view1");
        let p = db.create_query_view_path("design1", "view1").unwrap();
        assert_eq!(p, "testdb/_design/design1/_view/view1");
        let p = db.create_query_view_path("design+1", "view+1").unwrap();
        let encoded_design_id = encode_path_segment("design+1");
        let encoded_view_id = encode_path_segment("view+1");
        assert_eq!(p, format!("testdb/_design/{encoded_design_id}/_view/{encoded_view_id}"));
        assert_eq!(p, "testdb/_design/design%2B1/_view/view%2B1");
        let p = db.create_execute_update_path("design1", "update1", "123").unwrap();
        assert_eq!(p, "testdb/_design/design1/_update/update1/123");
        let p = db.create_compact_path("view1").unwrap();
        assert_eq!(p, "testdb/_compact/view1");
    }

    #[test]
    fn create_document_path_encodes_url_sensitive_id() {
        let client = Client::new_local_test().unwrap();
        let db = Database::new("testdb".to_string(), client);
        let p = db.create_document_path("a/b").unwrap();
        assert_eq!(p, "testdb/a%2Fb");
        let p = db.create_document_path("a b").unwrap();
        assert_eq!(p, "testdb/a%20b");
    }

    #[test]
    fn create_document_path_rejects_empty_and_underscore_ids() {
        let client = Client::new_local_test().unwrap();
        let db = Database::new("testdb".to_string(), client);
        assert!(db.create_document_path("").unwrap_err().is_not_found());
        let err = db.create_document_path("_all_docs").unwrap_err();
        assert!(err.to_string().to_lowercase().contains("underscore"));
        assert!(db.create_document_path("_design/views").is_err());
    }

    #[test]
    fn design_and_view_paths_reject_empty_names() {
        let client = Client::new_local_test().unwrap();
        let db = Database::new("testdb".to_string(), client);
        assert_eq!(
            db.create_design_path("").unwrap_err().status(),
            Some(StatusCode::BAD_REQUEST)
        );
        assert_eq!(
            db.create_query_view_path("", "view").unwrap_err().status(),
            Some(StatusCode::BAD_REQUEST)
        );
        assert_eq!(
            db.create_query_view_path("design", "").unwrap_err().status(),
            Some(StatusCode::BAD_REQUEST)
        );
        assert_eq!(
            db.create_execute_update_path("", "update", "doc").unwrap_err().status(),
            Some(StatusCode::BAD_REQUEST)
        );
        assert_eq!(
            db.create_execute_update_path("design", "", "doc").unwrap_err().status(),
            Some(StatusCode::BAD_REQUEST)
        );
        assert_eq!(
            db.create_compact_path("").unwrap_err().status(),
            Some(StatusCode::BAD_REQUEST)
        );
    }

    /// Unreachable port: if validation runs first, we get 404 — not a connection error.
    #[tokio::test]
    async fn get_empty_id_is_not_found_without_http() {
        let client = Client::new("http://127.0.0.1:1", "u", "p").unwrap();
        let db = Database::new("testdb".to_string(), client);
        let err = db.get::<Value>("").await.expect_err("empty id must fail");
        assert!(
            err.is_not_found(),
            "empty id must be not-found without contacting the server, got: {err}"
        );
    }

    #[tokio::test]
    async fn get_illegal_underscore_id_fails_without_http() {
        let client = Client::new("http://127.0.0.1:1", "u", "p").unwrap();
        let db = Database::new("testdb".to_string(), client);
        let err = db.get::<Value>("_all_docs").await.expect_err("underscore id must fail");
        assert!(
            !err.is_not_found(),
            "illegal underscore id must not look like a missing document"
        );
        let msg = err.to_string().to_lowercase();
        assert!(msg.contains("_all_docs") && (msg.contains("underscore") || msg.contains("illegal")));
    }

    #[test]
    fn validate_document_id_is_shared() {
        // Sanity: database path building relies on the shared helper.
        assert!(validate_document_id("ok-doc").is_ok());
    }

    fn build_json_response(body: &'static str) -> Response {
        let url = Url::parse("http://example.com").unwrap();
        let response = Builder::new().status(200).url(url).body(body).unwrap();
        Response::from(response)
    }

    fn assert_json_error(x: CouchResult<Baz>, expected: &str) {
        let msg = if let Err(CouchError::InvalidJson(err)) = x {
            err.message
        } else {
            panic!("unexpected error type");
        };
        assert_eq!(expected, msg);
    }

    #[derive(serde::Deserialize)]
    struct Baz {
        _baz: String,
    }

    #[tokio::test]
    async fn test_unexpected_json_error() {
        let response = build_json_response(r#"{"foo": "bar"}"#);
        let x = response.couch_json::<Baz>().await;
        assert_json_error(x, "error decoding response body for url (http://example.com/)");
    }

    #[tokio::test]
    async fn test_invalid_json_error() {
        let response = build_json_response("not even json");
        let x = response.couch_json::<Baz>().await;
        assert_json_error(x, "error decoding response body for url (http://example.com/)");
    }
}
