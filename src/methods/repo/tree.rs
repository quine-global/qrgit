use anyhow::Context;
use askama::Template;
use axum::{Extension, extract::Query, response::IntoResponse};
use gix::ObjectId;
use itertools::Itertools;
use serde::Deserialize;
use std::path::PathBuf;
use std::{
    fmt::{Display, Formatter},
    path::Path,
    sync::Arc,
};

use crate::database::schema::tree::{
    ArchivedSortedTree, ArchivedSortedTreeItem, ArchivedTreeItemKind, SortedTree, Tree, TreeItem,
    YokedSortedTree, YokedTreeItem, YokedTreeItemKeyUtf8,
};
use crate::{
    Git, ResponseEither,
    git::FileWithContent,
    into_response,
    methods::{
        filters,
        repo::{ChildPath, NotFound, Repository, RepositoryPath, Result},
    },
};

use super::log::get_branch_commits;

#[derive(Deserialize)]
pub struct UriQuery {
    id: Option<String>,
    #[serde(default)]
    raw: bool,
    #[serde(rename = "h")]
    branch: Option<Arc<str>>,
}

impl UriQuery {
    /// The query for the raw file at this same tree and branch.
    pub fn raw_link(&self) -> String {
        let query = self.to_string();
        let separator = if query.is_empty() { '?' } else { '&' };
        format!("{query}{separator}raw=true")
    }
}

impl Display for UriQuery {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let mut prefix = "?";

        if let Some(id) = self.id.as_deref() {
            write!(f, "{prefix}id={id}")?;
            prefix = "&";
        }

        if let Some(branch) = self.branch.as_deref() {
            write!(f, "{prefix}h={branch}")?;
        }

        Ok(())
    }
}

#[derive(Template)]
#[template(path = "partials/file_tree.html")]
pub struct FileTree<'a> {
    pub inner: &'a ArchivedSortedTree,
    pub base: &'a Repository,
    pub path_stack: String,
    pub query: &'a UriQuery,
    pub repo_path: Option<&'a Path>,
}

impl<'a> FileTree<'a> {
    pub fn new(
        inner: &'a ArchivedSortedTree,
        base: &'a Repository,
        path_stack: String,
        query: &'a UriQuery,
        repo_path: Option<&'a Path>,
    ) -> Self {
        Self {
            inner,
            base,
            path_stack,
            query,
            repo_path,
        }
    }

    pub fn get_next_repo_path_if_parent(&self, name: &str) -> Option<&Path> {
        self.repo_path.and_then(|v| v.strip_prefix(name).ok())
    }
}

#[derive(Template)]
#[template(path = "repo/tree.html")]
#[allow(clippy::module_name_repetitions)]
pub struct TreeView {
    pub repo: Repository,
    pub items: Vec<(YokedTreeItemKeyUtf8, usize, YokedTreeItem)>,
    pub query: UriQuery,
    pub repo_path: PathBuf,
    pub branch: Option<Arc<str>>,
    pub full_tree: YokedSortedTree,
}

#[derive(Template)]
#[template(path = "repo/file.html")]
pub struct FileView {
    pub repo: Repository,
    pub repo_path: PathBuf,
    pub query: UriQuery,
    pub file: FileWithContent,
    pub branch: Option<Arc<str>>,
    pub full_tree: YokedSortedTree,
}

enum LookupResult {
    RealPath,
    Children(Vec<(YokedTreeItemKeyUtf8, usize, YokedTreeItem)>),
}

pub async fn handle(
    Extension(repo): Extension<Repository>,
    Extension(RepositoryPath(repository_path)): Extension<RepositoryPath>,
    Extension(ChildPath(child_path)): Extension<ChildPath>,
    Extension(git): Extension<Arc<Git>>,
    Extension(db_orig): Extension<Arc<rocksdb::DB>>,
    Query(query): Query<UriQuery>,
) -> Result<impl IntoResponse> {
    let db = db_orig.clone();
    let git_path = repository_path.clone();
    let (query, repo, tree_id) = tokio::task::spawn_blocking(move || {
        let tree_id = if let Some(id) = query.id.as_deref() {
            let oid = ObjectId::from_hex(id.as_bytes())
                .map_err(|_| NotFound(format!("'{id}' isn't a tree hash")))?;
            anyhow::ensure!(
                matches!(oid.kind(), gix::hash::Kind::Sha1),
                "SHA-256 object IDs are not yet supported"
            );
            // The index has every repository's trees in one place, also those
            // of repositories it no longer shows.
            let ours = gix::open_opts(git_path, gix::open::Options::isolated())
                .context("Failed to open repository")?
                .has_object(oid);
            let tree_id = Tree::find(&db, oid)
                .context("Failed to lookup tree")?
                .filter(|_| ours)
                .ok_or_else(|| NotFound("Couldn't find tree with given id".into()))?;
            Some(tree_id)
        } else {
            let repository = crate::database::schema::repository::Repository::open(&db, &*repo)?
                .context("Repository does not exist")?;
            get_branch_commits(&repository, &db, query.branch.as_deref(), 1, 0)?
                .first()
                .map(|commit| commit.get().tree.to_native())
        };

        Ok::<_, anyhow::Error>((query, repo, tree_id))
    })
    .await
    .context("failed to join tree_id task")??;

    // Tags have no commits in the index, only their trees: look a tag's up by
    // git's id.
    let tree_id = match (tree_id, query.branch.clone()) {
        (Some(tree_id), _) => tree_id,
        (None, None) => return Err(anyhow::Error::from(NotFound("Branch not found".into())).into()),
        (None, Some(name)) => {
            let oid = git
                .clone()
                .repo(repository_path.clone(), None)
                .await?
                .tag_tree(name.clone())
                .await?;
            let db = db_orig.clone();
            tokio::task::spawn_blocking(move || Tree::find(&db, oid))
                .await
                .context("failed to join tag tree task")?
                .context("Failed to lookup tree")?
                .ok_or_else(|| anyhow::Error::from(NotFound(format!("The files at '{name}' aren't indexed"))))?
        }
    };

    let db = db_orig.clone();
    let (repo, child_path, lookup_result) = tokio::task::spawn_blocking(move || {
        if let Some(path) = &child_path {
            if let Some(item) =
                TreeItem::find_exact(&db, tree_id, path.as_os_str().as_encoded_bytes())?
            {
                if let ArchivedTreeItemKind::File = item.get().kind {
                    return Ok((repo, child_path, LookupResult::RealPath));
                }
            }
        }

        let path = child_path
            .as_ref()
            .map(|v| v.as_os_str().as_encoded_bytes())
            .unwrap_or_default();

        let tree_items = TreeItem::find_prefix(&db, tree_id, Some(path))
            // don't take the current path the user is on
            .filter_ok(|(k, _)| !k.get()[path.len()..].is_empty())
            // only take direct descendents
            .filter_ok(|(k, _)| {
                memchr::memrchr(b'/', &k.get()[path.len()..]).is_none_or(|v| v == 0)
            })
            .map_ok(|(k, v)| {
                (
                    k.try_map_project(|v, _| simdutf8::basic::from_utf8(v))
                        .expect("invalid utf8"),
                    path.len(),
                    v,
                )
            })
            .try_collect::<_, Vec<_>, _>()?;

        if tree_items.is_empty() {
            return Err(anyhow::Error::from(NotFound(
                "Path doesn't exist in tree".into(),
            )));
        }

        Ok::<_, anyhow::Error>((repo, child_path, LookupResult::Children(tree_items)))
    })
    .await
    .context("failed to join on tokio task")??;

    Ok(match lookup_result {
        LookupResult::RealPath => {
            let open_repo = git.repo(repository_path, query.branch.clone()).await?;
            let file = open_repo
                .path(child_path.clone(), query.id.as_deref(), !query.raw)
                .await?;

            if query.raw {
                ResponseEither::Right(file.content)
            } else {
                let db = db_orig.clone();
                let full_tree = tokio::task::spawn_blocking(move || SortedTree::get(tree_id, &db))
                    .await
                    .context("failed to join on tokio task")??
                    .context("missing file tree")?;

                ResponseEither::Left(ResponseEither::Right(into_response(FileView {
                    repo,
                    file,
                    branch: query.branch.clone(),
                    repo_path: child_path.unwrap_or_default(),
                    full_tree,
                    query,
                })))
            }
        }
        LookupResult::Children(items) => {
            let db = db_orig.clone();
            let full_tree = tokio::task::spawn_blocking(move || SortedTree::get(tree_id, &db))
                .await
                .context("failed to join on tokio task")??
                .context("missing file tree")?;

            ResponseEither::Left(ResponseEither::Left(into_response(TreeView {
                repo,
                items,
                branch: query.branch.clone(),
                query,
                repo_path: child_path.unwrap_or_default(),
                full_tree,
            })))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::UriQuery;

    #[test]
    fn raw_link_keeps_the_revision() {
        let link = |id: Option<&str>, branch: Option<&str>| {
            UriQuery {
                id: id.map(Into::into),
                raw: false,
                branch: branch.map(Into::into),
            }
            .raw_link()
        };

        assert_eq!(link(None, None), "?raw=true");
        assert_eq!(link(Some("abc"), None), "?id=abc&raw=true");
        assert_eq!(link(None, Some("v1")), "?h=v1&raw=true");
        assert_eq!(link(Some("abc"), Some("v1")), "?id=abc&h=v1&raw=true");
    }
}
