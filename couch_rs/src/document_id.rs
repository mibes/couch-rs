//! Validation for document ids and shared percent-encoding for `CouchDB` URL path segments
//! (document ids, design/view names, database names, etc.).

use crate::error::{CouchError, CouchResult};
use http::StatusCode;
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};

/// Path-segment encode set: encode URL-significant characters so a value
/// cannot introduce extra path segments, query, or fragment components.
/// See <https://url.spec.whatwg.org/#path-percent-encode-set> plus `/` and `%`.
///
/// `+` is also encoded (`%2B`) because `CouchDB`'s default `chttpd.decode_plus_to_space`
/// treats a bare `+` in the path as a space — so unencoded pluses corrupt values like `1+2`.
///
/// Characters that `CouchDB` allows in database names (`_`, `$`, `(`, `)`, `-`) are left
/// unencoded; they do not need stronger encoding than document path segments.
const PATH_SEGMENT_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'`')
    .add(b'{')
    .add(b'}')
    .add(b'/')
    .add(b'+');

/// Validates a document id before it is placed in a request path.
///
/// - Empty ids are treated as not found (no HTTP request should be made).
/// - Ids starting with `_` are rejected. Use design-document helpers (e.g. view
///   APIs) for `_design/…` and `_local/…` resources instead of document-path APIs.
///
/// # Errors
/// Returns [`CouchError`] when the id is empty or underscore-prefixed.
pub fn validate_document_id(id: &str) -> CouchResult<()> {
    if id.is_empty() {
        return Err(CouchError::new(
            "document id not found: id must not be empty".to_string(),
            StatusCode::NOT_FOUND,
        ));
    }

    if id.starts_with('_') {
        return Err(CouchError::new(
            format!(
                "document id '{id}' is illegal: document ids must not start with underscore \
                 (use design-document APIs for _design/ and _local/ resources)"
            ),
            StatusCode::BAD_REQUEST,
        ));
    }

    Ok(())
}

/// Rejects an empty path-segment name (database, design, view, update, index, …).
///
/// # Errors
/// Returns [`CouchError`] with status `400` when `value` is empty.
pub fn validate_non_empty(value: &str, label: &str) -> CouchResult<()> {
    if value.is_empty() {
        return Err(CouchError::new(
            format!("{label} must not be empty"),
            StatusCode::BAD_REQUEST,
        ));
    }
    Ok(())
}

/// Percent-encodes a value for use as a single URL path segment (document id, design
/// name, view name, database name, …).
#[must_use]
pub fn encode_path_segment(value: &str) -> String {
    utf8_percent_encode(value, PATH_SEGMENT_ENCODE_SET).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::CouchError;

    #[test]
    fn empty_id_is_not_found() {
        let err = validate_document_id("").expect_err("empty id must be rejected");
        assert!(err.is_not_found(), "empty id must surface as not found, got: {err}");
    }

    #[test]
    fn underscore_all_docs_fails_with_descriptive_message() {
        let err = validate_document_id("_all_docs").expect_err("underscore id must be rejected");
        assert!(
            !err.is_not_found(),
            "illegal underscore ids must not look like a missing document"
        );
        let msg = err.to_string();
        assert!(msg.contains("_all_docs"), "error should name the id, got: {msg}");
        assert!(
            msg.to_lowercase().contains("underscore"),
            "error should explain the underscore rule, got: {msg}"
        );
    }

    #[test]
    fn any_underscore_prefixed_id_is_rejected() {
        for id in [
            "_find",
            "_changes",
            "_index",
            "_bulk_docs",
            "_foo",
            "_",
            "_design/views",
            "_local/session",
            "_design",
            "_local",
        ] {
            let err = validate_document_id(id).expect_err("underscore id must be rejected");
            let msg = err.to_string();
            assert!(msg.contains(id), "error should name {id}, got: {msg}");
        }
    }

    #[test]
    fn normal_ids_are_accepted() {
        for id in ["doc1", "user_42", "order-7", "a.b"] {
            validate_document_id(id).unwrap_or_else(|e| panic!("{id} should be valid: {e}"));
        }
    }

    #[test]
    fn url_sensitive_characters_are_percent_encoded() {
        assert_eq!(encode_path_segment("a/b"), "a%2Fb");
        assert_eq!(encode_path_segment("a b"), "a%20b");
        assert_eq!(encode_path_segment("a?b"), "a%3Fb");
        assert_eq!(encode_path_segment("a#b"), "a%23b");
        assert_eq!(encode_path_segment("100%"), "100%25");
        // Must be %2B so CouchDB does not interpret + as a space in the path.
        assert_eq!(encode_path_segment("1+2"), "1%2B2");
    }

    #[test]
    fn encode_keeps_couchdb_dbname_safe_characters() {
        // Allowed in DB names per CouchDB docs; must not be over-encoded.
        assert_eq!(encode_path_segment("user_42"), "user_42");
        assert_eq!(encode_path_segment("order-7"), "order-7");
        assert_eq!(encode_path_segment("a$b"), "a$b");
        assert_eq!(encode_path_segment("a(b)c"), "a(b)c");
        assert_eq!(encode_path_segment("a.b"), "a.b");
        // + and / still need encoding in the HTTP path.
        assert_eq!(
            encode_path_segment("abcdefghijklmnopqrstuvwxyz+0123456789_$()-/"),
            "abcdefghijklmnopqrstuvwxyz%2B0123456789_$()-%2F"
        );
    }

    #[test]
    fn empty_id_error_status_is_404() {
        match validate_document_id("") {
            Err(CouchError::OperationFailed(details)) => {
                assert_eq!(details.status, StatusCode::NOT_FOUND);
            }
            other => panic!("expected OperationFailed not-found, got: {other:?}"),
        }
    }

    #[test]
    fn empty_segment_name_is_bad_request() {
        let err = validate_non_empty("", "design name").expect_err("empty name must fail");
        assert_eq!(err.status(), Some(StatusCode::BAD_REQUEST));
        assert!(err.to_string().contains("design name"));
        validate_non_empty("ok", "design name").expect("non-empty must pass");
    }
}
