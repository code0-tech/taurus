//! Project storage boundary for standard-library operations. A file reference
//! supplies an ID only. The engine supplies the project and top-level run.
use crate::types::errors::runtime_error::RuntimeError;
use async_trait::async_trait;
use serde_json::Value as Json;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Conflict {
    Rename,
    Replace,
    Fail,
}

#[derive(Debug, PartialEq)]
pub enum FileOperation {
    Write {
        path: String,
        content_type: String,
        body: String,
        conflict: Conflict,
    },
    Fetch {
        url: String,
        name: Option<String>,
    },
    ReadText(i64),
    ReadJson(i64),
    ByPath(String),
    Path(i64),
    Exists(String),
    DownloadUrl(i64),
    ListFiles {
        path: String,
        recursive: bool,
        pattern: String,
    },
    ListFolders {
        path: String,
        recursive: bool,
    },
    CreateFolder(String),
    Move {
        id: i64,
        destination: String,
        conflict: Conflict,
    },
    Rename {
        id: i64,
        name: String,
        conflict: Conflict,
    },
    Copy {
        id: i64,
        destination: String,
        conflict: Conflict,
    },
    Delete(i64),
    MoveFolder {
        path: String,
        destination: String,
    },
    DeleteFolder {
        path: String,
        recursive: bool,
    },
}

#[derive(Debug, PartialEq)]
pub struct FileScope {
    pub project_id: i64,
    pub execution_id: String,
}

#[async_trait]
pub trait FileService: Send + Sync {
    async fn execute(
        &self,
        scope: &FileScope,
        operation: FileOperation,
    ) -> Result<Json, RuntimeError>;
}

pub(crate) struct ProjectFiles {
    pub service: Arc<dyn FileService>,
    pub scope: FileScope,
}

impl ProjectFiles {
    pub fn bind(
        service: Option<&Arc<dyn FileService>>,
        project_id: i64,
        execution_id: &str,
    ) -> Option<Self> {
        if project_id <= 0 || execution_id.trim().is_empty() {
            return None;
        }
        Some(Self {
            service: Arc::clone(service?),
            scope: FileScope {
                project_id,
                execution_id: execution_id.to_owned(),
            },
        })
    }
}
