use std::{path::PathBuf, sync::Arc};

use askama::Template;
use axum::{
    http::{HeaderValue, StatusCode, header::RETRY_AFTER},
    response::{IntoResponse, Response},
};

use super::Repository;
use crate::{into_response, methods::filters};

/// For a repository the indexer hasn't been through yet: a 503, so crawlers
/// come back for the real page.
#[derive(Template)]
#[template(path = "repo/indexing.html")]
pub struct StillIndexing {
    repo: Repository,
    branch: Option<Arc<str>>,
}

impl StillIndexing {
    pub fn new(repository: PathBuf) -> Self {
        Self {
            repo: Repository(repository),
            branch: None,
        }
    }
}

impl IntoResponse for StillIndexing {
    fn into_response(self) -> Response {
        let mut response = (StatusCode::SERVICE_UNAVAILABLE, into_response(self)).into_response();
        response
            .headers_mut()
            .insert(RETRY_AFTER, HeaderValue::from_static("60"));
        response
    }
}
