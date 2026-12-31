use anyhow::{Context, Result, anyhow};
use axum::response::IntoResponse;
use bytes::{BufMut, Bytes, BytesMut, buf::Writer};
use comrak::{Options, options::Plugins};
use flate2::write::GzEncoder;
use gix::{
    ObjectId, ThreadSafeRepository,
    actor::SignatureRef,
    bstr::{BStr, BString, ByteSlice, ByteVec},
    diff::blob::platform::prepare_diff::Operation,
    object::Kind,
    objs::{CommitRef, TagRef, tree::EntryRef},
    prelude::TreeEntryRefExt,
    traverse::tree::visit::Action,
};
use itertools::Either;
use linkify::{LinkFinder, LinkKind};
use moka::future::Cache;
use std::{
    borrow::Cow,
    cell::Cell,
    collections::VecDeque,
    ffi::OsStr,
    fmt::{self, Arguments, Write},
    io::ErrorKind,
    iter::Copied,
    ops::ControlFlow,
    path::{Path, PathBuf},
    str::FromStr,
    sync::Arc,
    time::Duration,
};
use tar::Builder;
use time::{OffsetDateTime, UtcOffset};
use tracing::{error, instrument, warn};
use yoke::{Yoke, Yokeable};


use crate::{
    methods::{filters::DisplayHexBuffer, repo::NotFound},
    syntax_highlight::{ComrakHighlightAdapter, FileIdentifier, format_file, format_file_inner},
    unified_diff_builder::{Callback, UnifiedDiffBuilder},
};

/// Escape essential html
fn escape(text: &str, dest: &mut Vec<u8>) {
    for c in text.bytes() {
        match c {
            b'&' => dest.extend_from_slice(b"&amp;"),
            b'<' => dest.extend_from_slice(b"&lt;"),
            b'>' => dest.extend_from_slice(b"&gt;"),
            b'"' => dest.extend_from_slice(b"&quot;"),
            b'\'' => dest.extend_from_slice(b"&#39;"),
            _ => dest.push(c),
        }
    }
}

/// Find links in a BStr, make them clickable
pub fn linkify(text: &BStr) -> BString {
    let mut link_finder = LinkFinder::new();
    link_finder.url_must_have_scheme(true);

    let mut bytes = Vec::new();
    for span in link_finder.spans(&text.to_string()) {
        match span.kind() {
            Some(LinkKind::Url) => {
                let url = span.as_str().to_string();
                bytes.extend_from_slice(b"<a href=\"");
                escape(&url, &mut bytes);
                bytes.extend_from_slice(b"\" target=\"_blank\">");
                escape(span.as_str(), &mut bytes);
                bytes.extend_from_slice(b"</a>");
            },
            _ => {
                escape(span.as_str(), &mut bytes);
            }
        }
    }
    bytes.into()
}

type ReadmeCacheKey = (PathBuf, Option<Arc<str>>);

pub struct Git {
    /// By commit, the commit its diff starts from (None: its first
    /// parent) and whether it's highlighted.
    commits: Cache<(ObjectId, Option<ObjectId>, bool), Arc<Commit>, hashbrown::hash_map::DefaultHashBuilder>,
    readme_cache: Cache<
        ReadmeCacheKey,
        Option<(ReadmeFormat, Arc<str>)>,
        hashbrown::hash_map::DefaultHashBuilder,
    >,
    open_repositories:
        Cache<PathBuf, ThreadSafeRepository, hashbrown::hash_map::DefaultHashBuilder>,
}

impl Git {
    #[instrument]
    pub fn new() -> Self {
        Self {
            // By size, not count: a plain diff can be tens of megabytes.
            commits: Cache::builder()
                .time_to_live(Duration::from_secs(30))
                .weigher(|_, commit: &Arc<Commit>| {
                    u32::try_from(commit.diff.len() + commit.diff_stats.len() + 1024)
                        .unwrap_or(u32::MAX)
                })
                .max_capacity(MAX_CACHED_DIFF_BYTES)
                .build_with_hasher(hashbrown::hash_map::DefaultHashBuilder::default()),
            readme_cache: Cache::builder()
                .time_to_live(Duration::from_secs(30))
                .max_capacity(100)
                .build_with_hasher(hashbrown::hash_map::DefaultHashBuilder::default()),
            open_repositories: Cache::builder()
                .time_to_idle(Duration::from_secs(120))
                .max_capacity(100)
                .build_with_hasher(hashbrown::hash_map::DefaultHashBuilder::default()),
        }
    }
}

impl Git {
    #[instrument(skip(self))]
    pub async fn repo(
        self: Arc<Self>,
        repo_path: PathBuf,
        branch: Option<Arc<str>>,
    ) -> Result<Arc<OpenRepository>> {
        let repo = repo_path.clone();
        let repo = self
            .open_repositories
            .try_get_with_by_ref(&repo_path, async move {
                tokio::task::spawn_blocking(move || {
                    gix::open::Options::isolated()
                        .open_path_as_is(true)
                        .open(&repo)
                })
                .await
                .context("Failed to join Tokio task")
                .map_err(|e| std::io::Error::new(ErrorKind::Other, e))?
                .map_err(|err| {
                    error!("{}", err);
                    std::io::Error::new(ErrorKind::Other, "Failed to open repository")
                })
            })
            .await?;

        Ok(Arc::new(OpenRepository {
            git: self,
            cache_key: repo_path,
            repo,
            branch,
        }))
    }
}

pub struct OpenRepository {
    git: Arc<Git>,
    cache_key: PathBuf,
    repo: ThreadSafeRepository,
    branch: Option<Arc<str>>,
}

impl OpenRepository {
    #[allow(clippy::too_many_lines)]
    pub async fn path(
        self: Arc<Self>,
        path: Option<PathBuf>,
        tree_id: Option<&str>,
        formatted: bool,
    ) -> Result<FileWithContent> {
        let tree_id = tree_id
            .map(ObjectId::from_str)
            .transpose()
            .context("Failed to parse tree hash")?;

        tokio::task::spawn_blocking(move || {
            let repo = self.repo.to_thread_local();

            let mut tree = if let Some(tree_id) = tree_id {
                repo.find_tree(tree_id)
                    .context("Couldn't find tree with given id")?
            } else if let Some(branch) = &self.branch {
                find_ref(&repo, branch)?
                    .peel_to_tree()
                    .context("Couldn't find tree for reference")?
            } else {
                find_head(&repo)?
                    .peel_to_tree()
                    .context("Couldn't find HEAD for reference")?
            };

            if let Some(path) = path.as_ref() {
                let item = tree
                    .peel_to_entry_by_path(path)?
                    .ok_or_else(|| NotFound("Path doesn't exist in tree".into()))?;
                let object = item.object().context("Path in tree isn't an object")?;

                match object.kind {
                    Kind::Blob => {
                        let mut blob = object.into_blob();

                        let content = match (formatted, simdutf8::basic::from_utf8(&blob.data)) {
                            (true, Err(_)) => Content::Binary(vec![]),
                            (true, Ok(data)) if data.len() > MAX_DISPLAY_BYTES => {
                                Content::TooLarge(data.len())
                            }
                            (true, Ok(data)) => Content::Text(Cow::Owned(format_file(
                                data,
                                FileIdentifier::Path(path.as_path()),
                            )?)),
                            (false, Err(_)) => Content::Binary(blob.take_data()),
                            (false, Ok(_data)) => Content::Text(Cow::Owned(unsafe {
                                String::from_utf8_unchecked(blob.take_data())
                            })),
                        };

                        return Ok(FileWithContent { content });
                    }
                    _ => anyhow::bail!("bad object of type {:?}", object.kind),
                }
            }

            anyhow::bail!("bad object");
        })
        .await
        .context("Failed to join Tokio task")?
    }

    /// The git tree of a tag's commit.
    #[instrument(skip(self))]
    pub async fn tag_tree(self: Arc<Self>, tag: Arc<str>) -> Result<ObjectId> {
        tokio::task::spawn_blocking(move || {
            let repo = self.repo.to_thread_local();
            let tree = find_ref(&repo, &format!("refs/tags/{tag}"))?
                .peel_to_tree()
                .context("Couldn't find tree for tag")?;
            Ok(tree.id)
        })
        .await
        .context("Failed to join Tokio task")?
    }

    #[instrument(skip(self))]
    pub async fn tag_info(self: Arc<Self>) -> Result<Yoke<DetailedTag<'static>, Vec<u8>>> {
        tokio::task::spawn_blocking(move || {
            let tag_name = self.branch.clone().context("no tag given")?;
            let repo = self.repo.to_thread_local();
            let ref_name = format!("refs/tags/{tag_name}");

            let tag = match find_ref(&repo, &ref_name)?.peel_to_tag()
            {
                Ok(tag) => tag.detach().data,
                Err(error) => lightweight_tag_object_data(&repo, &ref_name, &tag_name)
                    .with_context(|| {
                        format!("Couldn't get to a tag from the given reference: {error}")
                    })?,
            };

            Yoke::try_attach_to_cart(tag, move |tag| {
                let tag = TagRef::from_bytes(tag, gix::hash::Kind::Sha1)?;

                let tagged_object = match tag.target_kind {
                    Kind::Commit => Some(TaggedObject::Commit(tag.target)),
                    Kind::Tree => Some(TaggedObject::Tree(tag.target)),
                    _ => None,
                };

                Ok::<_, anyhow::Error>(DetailedTag {
                    name: tag_name,
                    tagger: tag.tagger()?.map(TryInto::try_into).transpose()?,
                    tagged_object,
                    message: tag.message,
                })
            })
        })
        .await
        .context("Failed to join Tokio task")?
    }

    #[instrument(skip(self))]
    pub async fn readme(
        self: Arc<Self>,
    ) -> Result<Option<(ReadmeFormat, Arc<str>)>, Arc<anyhow::Error>> {
        // In this order, matched without regard to case (readme.md,
        // Readme.md): the first of these that the tree has is shown.
        const README_FILES: &[&str] = &["readme.md", "readme.markdown", "readme", "readme.txt"];

        let git = self.git.clone();

        git.readme_cache
            .try_get_with((self.cache_key.clone(), self.branch.clone()), async move {
                tokio::task::spawn_blocking(move || {
                    let repo = self.repo.to_thread_local();

                    let mut head = if let Some(reference) = &self.branch {
                        find_ref(&repo, reference)?
                    } else {
                        find_head(&repo)?
                    };

                    let commit = head.peel_to_commit().context(
                        "Couldn't find the commit that the HEAD of the repository refers to",
                    )?;
                    let tree = commit
                        .tree()
                        .context("Couldn't get the tree that the HEAD refers to")?;

                    // The top level's files; the tree is sorted bytewise, so
                    // README.md comes before readme.md if both are there.
                    let files: Vec<(String, ObjectId)> = tree
                        .iter()
                        .filter_map(Result::ok)
                        .filter(|entry| entry.mode().is_blob())
                        .map(|entry| (entry.filename().to_string(), entry.object_id()))
                        .collect();

                    for name in README_FILES {
                        let Some((_, oid)) = files.iter().find(|(file, _)| file.eq_ignore_ascii_case(name))
                        else {
                            continue;
                        };

                        let Some(blob) = repo
                            .find_object(*oid)
                            .ok()
                            .and_then(|v| v.try_into_blob().ok())
                        else {
                            continue;
                        };

                        let Ok(content) = simdutf8::basic::from_utf8(&blob.data) else {
                            continue;
                        };

                        if matches!(
                            Path::new(name).extension().and_then(OsStr::to_str),
                            Some("md" | "markdown")
                        ) {
                            let value = parse_and_transform_markdown(content);
                            return Ok(Some((ReadmeFormat::Markdown, Arc::from(value))));
                        }

                        return Ok(Some((ReadmeFormat::Plaintext, Arc::from(content))));
                    }

                    Ok(None)
                })
                .await
                .context("Failed to join Tokio task")?
            })
            .await
    }

    pub async fn default_branch(self: Arc<Self>) -> Result<Option<String>> {
        tokio::task::spawn_blocking(move || {
            let repo = self.repo.to_thread_local();
            let head = repo.head().context("Couldn't find HEAD of repository")?;
            Ok(head.referent_name().map(|v| v.shorten().to_string()))
        })
        .await
        .context("Failed to join Tokio task")?
    }

    #[instrument(skip(self))]
    pub async fn latest_commit(self: Arc<Self>, highlighted: bool) -> Result<Commit> {
        tokio::task::spawn_blocking(move || {
            let repo = self.repo.to_thread_local();

            let mut head = if let Some(reference) = &self.branch {
                find_ref(&repo, reference)?
            } else {
                find_head(&repo)?
            };

            let commit = head
                .peel_to_commit()
                .context("Couldn't find commit HEAD of repository refers to")?;
            let (diff_output, diff_stats) =
                fetch_diff_and_stats(&repo, &commit, None, highlighted)?;

            let oid = take_oid(commit.id)?;
            let inner = Yoke::try_attach_to_cart(commit.detach().data, |commit| {
                CommitInner::new(CommitRef::from_bytes(commit, gix::hash::Kind::Sha1)?, oid)
            })?;

            Ok(Commit {
                inner,
                diff_stats,
                diff: diff_output,
            })
        })
        .await
        .context("Failed to join Tokio task")?
    }

    #[instrument(skip_all)]
    pub async fn archive(
        self: Arc<Self>,
        res: tokio::sync::mpsc::Sender<Result<Bytes, anyhow::Error>>,
        cont: tokio::sync::oneshot::Sender<()>,
        commit: Option<&str>,
    ) -> Result<(), anyhow::Error> {
        let commit = commit
            .map(|id| {
                ObjectId::from_str(id).map_err(|_| NotFound(format!("'{id}' isn't a commit hash")))
            })
            .transpose()?;

        tokio::task::spawn_blocking(move || {
            let repo = self.repo.to_thread_local();

            let tree = if let Some(commit) = commit {
                find_commit(&repo, commit)?.tree()?
            } else if let Some(reference) = &self.branch {
                find_ref(&repo, reference)?.peel_to_tree()?
            } else {
                find_head(&repo)?.peel_to_tree()?
            };

            // tell the web server it can send response headers to the requester
            if cont.send(()).is_err() {
                return Err(anyhow!("requester gone"));
            }

            let buffer = BytesMut::with_capacity(BUFFER_CAP + 1024);
            let mut visitor = PathVisitor::new(ArchivalVisitor {
                repository: &repo,
                res,
                archive: Builder::new(GzEncoder::new(buffer.writer(), flate2::Compression::fast())),
            });

            tree.traverse().breadthfirst(&mut visitor)?;

            let visitor = visitor.into_inner();

            visitor.res.blocking_send(Ok(visitor
                .archive
                .into_inner()?
                .finish()?
                .into_inner()
                .freeze()))?;

            Ok::<_, anyhow::Error>(())
        })
        .await??;

        Ok(())
    }

    /// A commit id, or a branch or tag name (main, v1.0, tags/v1.0),
    /// peeled to its commit. Only refs: not the rest of rev-parse's
    /// syntax, some of which (`:/text`) searches the whole history.
    /// A commit hash (full, or 6 characters or more) or a branch or tag
    /// name, as the commit it names (resolve_commit_id).
    async fn resolve_commit(self: &Arc<Self>, name: &str) -> Result<ObjectId, Arc<anyhow::Error>> {
        let is_full_hash = name.len() == gix::hash::Kind::Sha1.len_in_hex();
        let name = name.to_string();
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            let repo = this.repo.to_thread_local();
            resolve_commit_id(&repo, &name, is_full_hash)
        })
        .await
        .context("Failed to join Tokio task")
        .map_err(Arc::new)?
        .map_err(Arc::new)
    }

    /// The commit, with its diff from `base` (a commit id or ref; None:
    /// its first parent).
    #[instrument(skip(self))]
    pub async fn commit(
        self: Arc<Self>,
        commit: &str,
        base: Option<&str>,
        highlighted: bool,
    ) -> Result<Arc<Commit>, Arc<anyhow::Error>> {
        let commit = self.resolve_commit(commit).await?;
        let base = match base {
            Some(base) => Some(self.resolve_commit(base).await?),
            None => None,
        };

        let git = self.git.clone();

        git.commits
            .try_get_with((commit, base, highlighted), async move {
                tokio::task::spawn_blocking(move || {
                    let repo = self.repo.to_thread_local();

                    let commit = find_commit(&repo, commit)?;
                    let base = base.map(|base| find_commit(&repo, base)).transpose()?;

                    let (diff_output, diff_stats) =
                        fetch_diff_and_stats(&repo, &commit, base.as_ref(), highlighted)?;

                    let oid = take_oid(commit.id)?;

                    let inner = Yoke::try_attach_to_cart(commit.detach().data, |commit| {
                        CommitInner::new(CommitRef::from_bytes(commit, gix::hash::Kind::Sha1)?, oid)
                    })?;

                    Ok(Arc::new(Commit {
                        inner,
                        diff_stats,
                        diff: diff_output,
                    }))
                })
                .await
                .context("Failed to join Tokio task")?
            })
            .await
    }
}

fn lightweight_tag_object_data(
    repo: &gix::Repository,
    reference_name: &str,
    tag_name: &str,
) -> Result<Vec<u8>> {
    let mut reference = repo
        .find_reference(reference_name)
        .context("Failed to reopen tag reference")?;
    let target = reference
        .follow_to_object()
        .context("Failed to resolve lightweight tag target")?;
    let target_kind = target.header()?.kind();

    if target_kind == Kind::Tag {
        anyhow::bail!("reference resolves to an annotated tag object");
    }

    Ok(format!("object {target}\ntype {target_kind}\ntag {tag_name}\n\n").into_bytes())
}

fn resolve_commit_id(
    repo: &gix::Repository,
    commit: &str,
    is_full_hash: bool,
) -> Result<ObjectId> {
    if is_full_hash {
        return ObjectId::from_str(commit)
            .map_err(|_| NotFound(format!("'{commit}' isn't a commit hash")).into());
    }

    // A branch or tag name (main, v1.0, tags/v1.0), peeled to its commit;
    // like git, a ref wins over a commit hash it also abbreviates. Only
    // refs: not the rest of rev-parse's syntax, some of which (`:/text`)
    // searches the whole history.
    if let Ok(mut reference) = repo.find_reference(commit) {
        return Ok(reference
            .peel_to_commit()
            .with_context(|| format!("'{commit}' doesn't point to a commit"))?
            .id);
    }

    if commit.len() < 6 {
        return Err(NotFound(format!(
            "No branch or tag called '{commit}', and commit hashes must be at least 6 characters long"
        ))
        .into());
    }

    let prefix = gix::hash::Prefix::from_hex(commit)
        .map_err(|_| NotFound(format!("No branch, tag or commit called '{commit}'")))?;

    match repo.objects.lookup_prefix(prefix, None) {
        Ok(Some(Ok(oid))) => Ok(oid),
        Ok(Some(Err(()))) => Err(anyhow!(
            "Commit hash '{commit}' is ambiguous, please specify more characters"
        )),
        Ok(None) => Err(NotFound(format!("Couldn't find commit with hash '{commit}'")).into()),
        Err(err) => Err(anyhow!("Failed to resolve commit hash '{commit}': {err}")),
    }
}

/// A branch or tag, by its short or full name; `NotFound` if there's none,
/// or if git wouldn't allow the name.
fn find_ref<'r>(repo: &'r gix::Repository, name: &str) -> Result<gix::Reference<'r>> {
    let not_found = || {
        NotFound(match name.strip_prefix("refs/tags/") {
            Some(tag) => format!("No tag called '{tag}'"),
            None => format!("No branch or tag called '{name}'"),
        })
    };
    let partial = <&gix::refs::PartialNameRef>::try_from(name).map_err(|_| not_found())?;

    Ok(repo.try_find_reference(partial)?.ok_or_else(not_found)?)
}

/// HEAD; `NotFound` in a repository that has no commits yet.
fn find_head(repo: &gix::Repository) -> Result<gix::Reference<'_>> {
    if repo
        .head()
        .context("Couldn't find HEAD of repository")?
        .is_unborn()
    {
        return Err(NotFound("This repository has no commits on its default branch".into()).into());
    }

    repo.find_reference("HEAD")
        .context("Couldn't find HEAD of repository")
}

/// The commit with this hash (or that the tag with this hash is of);
/// `NotFound` if there's none, or if it's something else's.
fn find_commit(repo: &gix::Repository, id: ObjectId) -> Result<gix::Commit<'_>> {
    let object = repo
        .try_find_object(id)?
        .ok_or_else(|| NotFound(format!("Couldn't find commit '{id}'")))?;
    let object = if object.kind == Kind::Tag {
        object.peel_tags_to_end()?
    } else {
        object
    };

    if object.kind != Kind::Commit {
        return Err(NotFound(format!("'{id}' isn't a commit")).into());
    }

    Ok(object.try_into_commit()?)
}

fn take_oid(v: ObjectId) -> Result<[u8; 20]> {
    v.as_slice()
        .try_into()
        .map_err(|_| anyhow!("SHA-256 object IDs are not yet supported"))
}

const BUFFER_CAP: usize = 512 * 1024;

pub trait PathVisitorHandler {
    fn visit(&mut self, entry: &EntryRef<'_>, path: &BStr) -> Action;
}

struct ArchivalVisitor<'a> {
    repository: &'a gix::Repository,
    res: tokio::sync::mpsc::Sender<Result<Bytes, anyhow::Error>>,
    archive: Builder<GzEncoder<Writer<BytesMut>>>,
}

impl PathVisitorHandler for ArchivalVisitor<'_> {
    fn visit(&mut self, entry: &EntryRef<'_>, path: &BStr) -> Action {
        let entry = entry.attach(self.repository);

        let Ok(object) = entry.object() else {
            return ControlFlow::Continue(true);
        };

        if object.kind != Kind::Blob {
            return ControlFlow::Continue(true);
        }

        let blob = object.into_blob();

        // `append_data` and `append_link` write paths too long for the header
        // (100 bytes) as GNU long names.
        let path = path.to_path_lossy();
        let mut header = tar::Header::new_gnu();
        let result = if entry.mode().is_link() {
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_mode(0o777);
            header.set_size(0);
            self.archive
                .append_link(&mut header, path, blob.data.to_path_lossy())
        } else {
            // Unset, it's the pre-POSIX type, where a name ending in "/" (as
            // a long path cut to 100 bytes can) means a directory.
            header.set_entry_type(tar::EntryType::Regular);
            header.set_mode(if entry.mode().is_executable() {
                0o755
            } else {
                0o644
            });
            header.set_size(blob.data.len() as u64);
            self.archive
                .append_data(&mut header, path, blob.data.as_slice())
        };

        // Better a download that fails than one with files missing.
        if let Err(error) = result {
            warn!(%error, "Failed to append to archive");
            return ControlFlow::Break(());
        }

        if self.archive.get_ref().get_ref().get_ref().len() >= BUFFER_CAP {
            let b = self.archive.get_mut().get_mut().get_mut().split().freeze();

            if self.res.blocking_send(Ok(b)).is_err() {
                return ControlFlow::Break(());
            }
        }

        ControlFlow::Continue(true)
    }
}

pub struct PathVisitor<T> {
    path_deque: VecDeque<BString>,
    path: BString,
    inner: T,
}

impl<T> PathVisitor<T> {
    pub fn new(inner: T) -> Self {
        Self {
            path_deque: VecDeque::new(),
            path: BString::default(),
            inner,
        }
    }

    pub fn into_inner(self) -> T {
        self.inner
    }

    fn pop_element(&mut self) {
        if let Some(pos) = memchr::memrchr(b'/', &self.path) {
            self.path.resize(pos, 0);
        } else {
            self.path.clear();
        }
    }

    fn push_element(&mut self, name: &BStr) {
        if name.is_empty() {
            return;
        }
        if !self.path.is_empty() {
            self.path.push(b'/');
        }
        self.path.push_str(name);
    }
}

impl<T: PathVisitorHandler> gix::traverse::tree::Visit for PathVisitor<T> {
    fn pop_front_tracked_path_and_set_current(&mut self) {
        self.path = self
            .path_deque
            .pop_front()
            .expect("every call is matched with push_tracked_path_component");
    }

    fn pop_back_tracked_path_and_set_current(&mut self) {
        self.path = self.path_deque.pop_back().unwrap_or_default();
    }

    fn push_back_tracked_path_component(&mut self, component: &BStr) {
        self.push_element(component);
        self.path_deque.push_back(self.path.clone());
    }

    fn push_path_component(&mut self, component: &BStr) {
        self.push_element(component);
    }

    fn pop_path_component(&mut self) {
        self.pop_element();
    }

    fn visit_tree(&mut self, entry: &EntryRef<'_>) -> Action {
        self.inner.visit(entry, self.path.as_ref())
    }

    fn visit_nontree(&mut self, entry: &EntryRef<'_>) -> Action {
        self.inner.visit(entry, self.path.as_ref())
    }
}

fn parse_and_transform_markdown(s: &str) -> String {
    let mut plugins = Plugins::default();

    plugins.render.codefence_syntax_highlighter = Some(&ComrakHighlightAdapter);

    // enable gfm extensions
    // https://github.github.com/gfm/
    let mut options = Options::default();
    options.extension.autolink = true;
    options.extension.footnotes = true;
    options.extension.strikethrough = true;
    options.extension.table = true;
    options.extension.tagfilter = true;
    options.extension.tasklist = true;

    comrak::markdown_to_html_with_plugins(s, &options, &plugins)
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ReadmeFormat {
    Markdown,
    Plaintext,
}

#[derive(Debug)]
#[allow(unused)]
pub struct FileWithContent {
    pub content: Content,
}

/// The largest file shown on its page; past it, the page links to the raw
/// file instead. Every line is wrapped in markup and the whole page is built
/// in memory, so a few big files at once ran the process out of it.
const MAX_DISPLAY_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug)]
pub enum Content {
    Text(Cow<'static, str>),
    Binary(Vec<u8>),
    /// Text too large for a page (its size in bytes). Never for raw files.
    TooLarge(usize),
}

impl IntoResponse for Content {
    fn into_response(self) -> axum::response::Response {
        use axum::http;

        match self {
            Self::Text(t) => {
                let headers = [(
                    http::header::CONTENT_TYPE,
                    http::HeaderValue::from_static("text/plain; charset=UTF-8"),
                )];

                (headers, t).into_response()
            }
            Self::TooLarge(_) => http::StatusCode::PAYLOAD_TOO_LARGE.into_response(),
            Self::Binary(b) => {
                let headers = [(
                    http::header::CONTENT_TYPE,
                    http::HeaderValue::from_static("application/octet-stream"),
                )];

                (headers, b).into_response()
            }
        }
    }
}

#[derive(Debug)]
pub enum TaggedObject<'a> {
    Commit(&'a BStr),
    Tree(&'a BStr),
}

#[derive(Debug, Yokeable)]
pub struct DetailedTag<'a> {
    pub name: Arc<str>,
    pub tagger: Option<CommitUser<'a>>,
    pub message: &'a BStr,
    pub tagged_object: Option<TaggedObject<'a>>,
}

#[derive(Debug)]
pub struct CommitUser<'a> {
    name: &'a BStr,
    email: &'a BStr,
    time: (i64, i32),
}

impl<'a> TryFrom<SignatureRef<'a>> for CommitUser<'a> {
    type Error = anyhow::Error;

    fn try_from(v: SignatureRef<'a>) -> Result<Self> {
        Ok(CommitUser {
            name: v.name,
            email: v.email,
            time: (v.time()?.seconds, v.time()?.offset),
            // time: OffsetDateTime::from_unix_timestamp(v.time.seconds)?
            //     .to_offset(UtcOffset::from_whole_seconds(v.time.offset)?),
        })
    }
}

impl CommitUser<'_> {
    pub fn name(&self) -> &BStr {
        self.name
    }

    pub fn email(&self) -> &BStr {
        self.email
    }

    pub fn time(&self) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(self.time.0)
            .unwrap()
            .to_offset(UtcOffset::from_whole_seconds(self.time.1).unwrap())
    }
}

#[derive(Debug)]
pub struct Commit {
    inner: yoke::Yoke<CommitInner<'static>, Vec<u8>>,
    pub diff_stats: String,
    pub diff: String,
}

impl Commit {
    pub fn get(&self) -> &CommitInner<'_> {
        self.inner.get()
    }
}

#[derive(Debug, Yokeable)]
pub struct CommitInner<'a> {
    author: CommitUser<'a>,
    committer: CommitUser<'a>,
    oid: [u8; 20],
    tree: &'a BStr,
    parents: SmallVec<&'a BStr>,
    summary: Cow<'a, BStr>,
    body: &'a BStr,
}

#[derive(Debug)]
enum SmallVec<T> {
    None,
    One(T),
    Many(Vec<T>),
}

impl<T: Copy> SmallVec<T> {
    #[allow(clippy::type_complexity)]
    fn iter(
        &self,
    ) -> Either<std::iter::Empty<T>, Either<std::iter::Once<T>, Copied<std::slice::Iter<T>>>> {
        match self {
            Self::None => Either::Left(std::iter::empty()),
            Self::One(v) => Either::Right(Either::Left(std::iter::once(*v))),
            Self::Many(v) => Either::Right(Either::Right(v.iter().copied())),
        }
    }
}

impl<'a> CommitInner<'a> {
    pub fn new(commit: gix::worktree::object::CommitRef<'a>, oid: [u8; 20]) -> Result<Self> {
        let message = commit.message();
        Ok(CommitInner {
            author: CommitUser::try_from(commit.author()?)?,
            committer: CommitUser::try_from(commit.committer()?)?,
            oid,
            tree: commit.tree,
            parents: commit.parents.into_inner().map_or_else(
                |inner| {
                    if inner.is_empty() {
                        SmallVec::None
                    } else {
                        SmallVec::Many(inner.into_vec())
                    }
                },
                |[v]| SmallVec::One(v),
            ),

            summary: message.summary(),
            body: message.body.unwrap_or_else(|| BStr::new("")),
        })
    }
}

impl CommitInner<'_> {
    pub fn author(&self) -> &CommitUser<'_> {
        &self.author
    }

    pub fn committer(&self) -> &CommitUser<'_> {
        &self.committer
    }

    pub fn oid(&self) -> DisplayHexBuffer<20> {
        let mut buf = const_hex::Buffer::new();
        buf.format(&self.oid);
        DisplayHexBuffer(buf)
    }

    pub fn tree(&self) -> &BStr {
        self.tree
    }

    pub fn parents(&self) -> impl Iterator<Item = &BStr> {
        self.parents.iter()
    }

    pub fn summary(&self) -> &BStr {
        &self.summary
    }

    pub fn body(&self) -> &BStr {
        self.body
    }

    pub fn body_html_links(&self) -> BString {
        linkify(self.body)
    }
}

/// How much of the commit cache's diffs to keep, in bytes.
const MAX_CACHED_DIFF_BYTES: u64 = 64 * 1024 * 1024;

/// A diff page is syntax-highlighted up to here, which makes it about nine
/// times bigger, and shown up to `MAX_DISPLAY_BYTES`. A commit of generated
/// pages (75 MB of diff) was a 647 MB page and took 2.5 GB of memory.
const MAX_HIGHLIGHTED_DIFF_BYTES: usize = 512 * 1024;

/// What a line's markup counts for, so that many short lines add up too.
const DIFF_LINE_OVERHEAD: usize = 40;

/// How much of a diff page has been written, over all of its files.
#[derive(Default)]
struct DiffBudget {
    used: Cell<usize>,
    truncated: Cell<bool>,
}

impl DiffBudget {
    /// Whether `data` is to be shown. After the first thing that doesn't fit,
    /// nothing is, so that what's left out is all at the end.
    fn take(&self, data: &str) -> bool {
        let used = self.used.get() + data.len() + DIFF_LINE_OVERHEAD;
        if self.truncated.get() || used > MAX_DISPLAY_BYTES {
            self.truncated.set(true);
            return false;
        }
        self.used.set(used);
        true
    }

    fn highlight(&self) -> bool {
        self.used.get() <= MAX_HIGHLIGHTED_DIFF_BYTES
    }
}

#[instrument(skip(repo, commit))]
fn fetch_diff_and_stats(
    repo: &gix::Repository,
    commit: &gix::Commit<'_>,
    base: Option<&gix::Commit<'_>>,
    highlight: bool,
) -> Result<(String, String)> {
    const WIDTH: usize = 80;

    let current_tree = commit.tree().context("Couldn't get tree for the commit")?;
    let current_tree_id = current_tree.id;
    let parent_tree = if let Some(base) = base {
        base.tree().context("Couldn't get tree for the base commit")?
    } else {
        commit
            .ancestors()
            .first_parent_only()
            .all()?
            .nth(1)
            .transpose()?
            .map(|v| v.object())
            .transpose()?
            .map(|v| v.tree())
            .transpose()?
            .unwrap_or_else(|| repo.empty_tree())
    };

    let mut diffs = Vec::new();
    let mut diff_output = String::new();
    let budget = DiffBudget::default();

    let mut resource_cache = repo.diff_resource_cache_for_tree_diff()?;

    let mut changes = parent_tree.changes()?;
    changes.options(|opts| {
        opts.track_path().track_rewrites(None);
    });
    changes.for_each_to_obtain_tree_with_cache(
        &current_tree,
        &mut repo.diff_resource_cache_for_tree_diff()?,
        |change| {
            if highlight {
                DiffBuilder {
                    output: &mut diff_output,
                    resource_cache: &mut resource_cache,
                    diffs: &mut diffs,
                    formatter: SyntaxHighlightedDiffFormatter::new(
                        change.location().to_path().unwrap(),
                        &budget,
                    ),
                }
                .handle(change)
            } else {
                DiffBuilder {
                    output: &mut diff_output,
                    resource_cache: &mut resource_cache,
                    diffs: &mut diffs,
                    formatter: PlainDiffFormatter,
                }
                .handle(change)
            }
        },
    )?;

    if budget.truncated.get() {
        diff_output.push_str(
            "\n<span class=\"diff-file-header\">This diff is too large to show in full.",
        );
        // The patch is always from the first parent.
        if base.is_none() {
            write!(
                diff_output,
                " <a href=\"patch?id={}\">The patch</a> has all of it.",
                commit.id
            )
            .unwrap();
        }
        diff_output.push_str("</span>\n");
    }

    let (max_file_name_length, max_change_length, files_changed, insertions, deletions) =
        diffs.iter().fold(
            (0, 0, 0, 0, 0),
            |(max_file_name_length, max_change_length, files_changed, insertions, deletions),
             stats| {
                (
                    max_file_name_length.max(stats.path.len()),
                    max_change_length
                        .max(((stats.insertions + stats.deletions + 1).ilog10() + 1) as usize),
                    files_changed + 1,
                    insertions + stats.insertions,
                    deletions + stats.deletions,
                )
            },
        );

    let mut diff_stats = String::new();

    let total_changes = insertions + deletions;

    for diff in &diffs {
        let local_changes = diff.insertions + diff.deletions;
        let width = WIDTH.min(local_changes);

        // Calculate proportions of `+` and `-` within the total width.
        // A change with no insertions or deletions (e.g. a mode-only change)
        // makes the total 0, in which case both widths are 0.
        let addition_width = (width * diff.insertions).checked_div(total_changes).unwrap_or(0);
        let deletion_width = (width * diff.deletions).checked_div(total_changes).unwrap_or(0);
        let remaining_width = width - (addition_width + deletion_width);
        let adjusted_addition_width = addition_width + remaining_width.min(diff.insertions);
        let adjusted_deletion_width =
            deletion_width + (remaining_width - remaining_width.min(diff.insertions));

        // Generate the string representation
        let plus_str = "+".repeat(adjusted_addition_width);
        let minus_str = "-".repeat(adjusted_deletion_width);

        // Highlighted stats are HTML: escape the file name, and pad it by
        // its unescaped length so the columns still line up.
        let file = diff.path.as_str();
        let padding = " ".repeat(max_file_name_length.saturating_sub(file.len()));
        if highlight && !diff.deleted {
            // Relative (tree/…, from /<repo>/commit or /<repo>/diff): a
            // commit's diff is cached by commit alone, so it can't name
            // the repo, and the same commit can be in several.
            write!(
                diff_stats,
                r#" <a href="tree/{}?id={current_tree_id}">{}</a>{padding}"#,
                url_path(file),
                v_htmlescape::escape(file)
            )
            .unwrap();
        } else if highlight {
            write!(diff_stats, " {}{padding}", v_htmlescape::escape(file)).unwrap();
        } else {
            write!(diff_stats, " {file}{padding}").unwrap();
        }
        writeln!(diff_stats, " | {local_changes:max_change_length$} {plus_str}{minus_str}").unwrap();
    }

    for (i, (singular_desc, plural_desc, amount)) in [
        ("file changed", "files changed", files_changed),
        ("insertion(+)", "insertions(+)", insertions),
        ("deletion(-)", "deletions(-)", deletions),
    ]
    .into_iter()
    .enumerate()
    {
        if amount == 0 {
            continue;
        }

        let prefix = if i == 0 { "" } else { "," };

        let desc = if amount == 1 {
            singular_desc
        } else {
            plural_desc
        };

        write!(diff_stats, "{prefix} {amount} {desc}")?;
    }

    // TODO: emit 'create mode 100644 pure-black-background-f82588d3.jpg' here

    writeln!(diff_stats)?;

    Ok((diff_output, diff_stats))
}

#[derive(Default, Debug)]
struct FileDiff {
    path: String,
    insertions: usize,
    deletions: usize,
    /// Gone in the new tree: nothing to link to.
    deleted: bool,
}

trait DiffFormatter {
    fn file_header(&self, output: &mut String, data: fmt::Arguments<'_>);

    fn binary(
        &self,
        output: &mut String,
        left: &str,
        right: &str,
        left_content: &[u8],
        right_content: &[u8],
    );
}

struct DiffBuilder<'a, F> {
    output: &'a mut String,
    resource_cache: &'a mut gix::diff::blob::Platform,
    diffs: &'a mut Vec<FileDiff>,
    formatter: F,
}

impl<F: DiffFormatter + Callback> DiffBuilder<'_, F> {
    #[allow(clippy::too_many_lines)]
    fn handle(
        &mut self,
        change: gix::object::tree::diff::Change<'_, '_, '_>,
    ) -> Result<gix::object::tree::diff::Action> {
        if !change.entry_mode().is_blob_or_symlink() {
            return Ok(ControlFlow::Continue(()));
        }

        let mut diff = FileDiff {
            path: change.location().to_string(),
            insertions: 0,
            deletions: 0,
            deleted: false,
        };
        let change = change.diff(self.resource_cache)?;

        let prep = change.resource_cache.prepare_diff()?;
        diff.deleted = prep.new.id.is_null();

        self.formatter.file_header(
            self.output,
            format_args!(
                "diff --git a/{} b/{}",
                prep.old.rela_path, prep.new.rela_path
            ),
        );

        if prep.old.id.is_null() {
            self.formatter.file_header(
                self.output,
                format_args!("new file mode {}", prep.new.mode.as_octal_str()),
            );
        } else if prep.new.id.is_null() {
            self.formatter.file_header(
                self.output,
                format_args!("deleted file mode {}", prep.old.mode.as_octal_str()),
            );
        } else if prep.new.mode != prep.old.mode {
            self.formatter.file_header(
                self.output,
                format_args!("old mode {}", prep.old.mode.as_octal_str()),
            );
            self.formatter.file_header(
                self.output,
                format_args!("new mode {}", prep.new.mode.as_octal_str()),
            );
        }

        // copy from
        // copy to
        // rename old
        // rename new
        // rename from
        // rename to
        // similarity index
        // dissimilarity index

        let (index_suffix_sep, index_suffix) = if prep.old.mode == prep.new.mode {
            (" ", prep.new.mode.as_octal_str())
        } else {
            ("", BStr::new(&[]))
        };

        let old_path = if prep.old.id.is_null() {
            Cow::Borrowed("/dev/null")
        } else {
            Cow::Owned(format!("a/{}", prep.old.rela_path))
        };

        let new_path = if prep.new.id.is_null() {
            Cow::Borrowed("/dev/null")
        } else {
            Cow::Owned(format!("b/{}", prep.new.rela_path))
        };

        match prep.operation {
            Operation::InternalDiff { algorithm } => {
                self.formatter.file_header(
                    self.output,
                    format_args!(
                        "index {}..{}{index_suffix_sep}{index_suffix}",
                        prep.old.id.to_hex_with_len(7),
                        prep.new.id.to_hex_with_len(7)
                    ),
                );
                self.formatter
                    .file_header(self.output, format_args!("--- {old_path}"));
                self.formatter
                    .file_header(self.output, format_args!("+++ {new_path}"));

                let old_source = gix::diff::blob::sources::byte_lines(
                    prep.old.data.as_slice().unwrap_or_default(),
                );
                let new_source = gix::diff::blob::sources::byte_lines(
                    prep.new.data.as_slice().unwrap_or_default(),
                );
                let input = gix::diff::blob::InternedInput::new(old_source, new_source);

                let changes =
                    gix::diff::blob::diff_with_slider_heuristics(algorithm, &input);
                UnifiedDiffBuilder::with_writer(&input, &mut *self.output, &mut self.formatter)
                    .write(&changes);

                diff.deletions += changes.count_removals() as usize;
                diff.insertions += changes.count_additions() as usize;
            }
            Operation::ExternalCommand { .. } => {}
            Operation::SourceOrDestinationIsBinary => {
                self.formatter.file_header(
                    self.output,
                    format_args!(
                        "index {}..{}{index_suffix_sep}{index_suffix}",
                        prep.old.id, prep.new.id,
                    ),
                );

                self.formatter.binary(
                    self.output,
                    old_path.as_ref(),
                    new_path.as_ref(),
                    prep.old.data.as_slice().unwrap_or_default(),
                    prep.new.data.as_slice().unwrap_or_default(),
                );
            }
        }

        self.diffs.push(diff);

        self.resource_cache.clear_resource_cache_keep_allocation();
        Ok(ControlFlow::Continue(()))
    }
}

struct PlainDiffFormatter;

impl DiffFormatter for PlainDiffFormatter {
    fn file_header(&self, output: &mut String, data: fmt::Arguments<'_>) {
        writeln!(output, "{data}").unwrap();
    }

    fn binary(
        &self,
        output: &mut String,
        left: &str,
        right: &str,
        _left_content: &[u8],
        _right_content: &[u8],
    ) {
        // todo: actually perform the diff and write a `GIT binary patch` out
        writeln!(output, "Binary files {left} and {right} differ").unwrap();
    }
}

impl Callback for PlainDiffFormatter {
    fn addition(&mut self, data: &str, dst: &mut String) {
        write!(dst, "+{data}").unwrap();
    }

    fn remove(&mut self, data: &str, dst: &mut String) {
        write!(dst, "-{data}").unwrap();
    }

    fn context(&mut self, data: &str, dst: &mut String) {
        write!(dst, " {data}").unwrap();
    }
}

struct SyntaxHighlightedDiffFormatter<'a> {
    path: &'a Path,
    budget: &'a DiffBudget,
}

impl<'a> SyntaxHighlightedDiffFormatter<'a> {
    fn new(path: &'a Path, budget: &'a DiffBudget) -> Self {
        Self { path, budget }
    }

    fn write(&self, output: &mut String, class: &str, data: &str) {
        if !self.budget.take(data) {
            return;
        }
        write!(output, r#"<span class="diff-{class}">"#).unwrap();
        if !self.budget.highlight() {
            v_htmlescape::b_escape(data.as_bytes(), output);
        } else if let Err(error) =
            format_file_inner(output, data, FileIdentifier::Path(self.path), false)
        {
            tracing::warn!(?error, "Syntax highlighting failed for diff line, falling back to plain text");
            v_htmlescape::b_escape(data.as_bytes(), output);
        }
        output.push_str("</span>");
    }
}

impl DiffFormatter for SyntaxHighlightedDiffFormatter<'_> {
    fn file_header(&self, output: &mut String, data: Arguments<'_>) {
        // The header holds file names, which are anything a commit says:
        // escape them, this is HTML.
        let header = data.to_string();
        if !self.budget.take(&header) {
            return;
        }
        write!(output, r#"<span class="diff-file-header">"#).unwrap();
        write!(output, "{}", v_htmlescape::escape(&header)).unwrap();
        output.push_str("</span>\n");
    }

    fn binary(
        &self,
        output: &mut String,
        left: &str,
        right: &str,
        _left_content: &[u8],
        _right_content: &[u8],
    ) {
        if self.budget.truncated.get() {
            return;
        }
        let (left, right) = (v_htmlescape::escape(left), v_htmlescape::escape(right));
        write!(output, "Binary files {left} and {right} differ").unwrap();
    }
}

impl Callback for SyntaxHighlightedDiffFormatter<'_> {
    fn addition(&mut self, data: &str, dst: &mut String) {
        self.write(dst, "add-line", data);
    }

    fn remove(&mut self, data: &str, dst: &mut String) {
        self.write(dst, "remove-line", data);
    }

    fn context(&mut self, data: &str, dst: &mut String) {
        self.write(dst, "context", data);
    }
}

/// A repository path for a URL's path: each byte that isn't unreserved
/// (RFC 3986) or `/` percent-encoded, so `#`, `?`, `%`, spaces and quotes
/// in a file name stay part of it (and out of the HTML around it).
pub fn url_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/') {
            out.push(char::from(byte));
        } else {
            write!(out, "%{byte:02X}").unwrap();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{
        ArchivalVisitor, NotFound, PathVisitor, fetch_diff_and_stats, lightweight_tag_object_data,
    };
    use bytes::{BufMut, BytesMut};
    use flate2::write::GzEncoder;
    use gix::{ObjectId, bstr::ByteSlice, object::Kind, objs::TagRef};
    use std::{
        fs,
        path::{Path, PathBuf},
        process::Command,
        str::FromStr,
    };
    use tar::Builder;
    use uuid::Uuid;

    struct TempRepo {
        path: PathBuf,
    }

    impl TempRepo {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("gitore-tag-test-{}", Uuid::new_v4()));
            fs::create_dir_all(&path).unwrap();

            git(&path, &["init"]);
            git(&path, &["config", "user.name", "gitore-test"]);
            git(&path, &["config", "user.email", "gitore@example.com"]);
            git(&path, &["config", "commit.gpgsign", "false"]);
            git(&path, &["config", "tag.gpgsign", "false"]);

            fs::write(path.join("README.md"), "hello\n").unwrap();
            git(&path, &["add", "README.md"]);
            git(&path, &["commit", "-m", "initial"]);

            Self { path }
        }
    }

    impl Drop for TempRepo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn git(repo: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(repo)
            .status()
            .unwrap();
        assert!(status.success(), "git {:?} failed", args);
    }

    #[test]
    fn lightweight_tag_object_data_synthesizes_a_parseable_tag() {
        let repo_dir = TempRepo::new();
        git(&repo_dir.path, &["tag", "lw"]);

        let repo = gix::open(&repo_dir.path).unwrap();
        let bytes = lightweight_tag_object_data(&repo, "refs/tags/lw", "lw").unwrap();
        let tag = TagRef::from_bytes(&bytes, gix::hash::Kind::Sha1).unwrap();

        assert_eq!(tag.target_kind, Kind::Commit);
        assert_eq!(
            tag.target.as_bstr(),
            repo.head()
                .unwrap()
                .id()
                .unwrap()
                .to_string()
                .as_bytes()
                .as_bstr()
        );
        assert!(tag.tagger.is_none());
        assert!(tag.message.trim().is_empty());
    }

    #[test]
    fn lightweight_tag_object_data_rejects_annotated_tags() {
        let repo_dir = TempRepo::new();
        git(&repo_dir.path, &["tag", "-a", "ann", "-m", "annotated"]);

        let repo = gix::open(&repo_dir.path).unwrap();

        assert!(lightweight_tag_object_data(&repo, "refs/tags/ann", "ann").is_err());
    }

    #[test]
    fn mode_only_change_does_not_panic() {
        let repo_dir = TempRepo::new();

        // flip the blob mode in the index without touching the working tree
        git(&repo_dir.path, &["update-index", "--chmod=+x", "README.md"]);
        git(&repo_dir.path, &["commit", "-m", "chmod"]);

        let repo = gix::open(&repo_dir.path).unwrap();
        let mut head = repo.head().unwrap();
        let commit = head.peel_to_commit_in_place().unwrap();

        let (diff_output, diff_stats) = fetch_diff_and_stats(&repo, &commit, None, false).unwrap();

        assert!(diff_output.contains("diff --git a/README.md b/README.md"));
        assert!(diff_stats.contains("README.md | 0"));
        assert!(diff_stats.contains("1 file changed"));
    }
    fn head_diff(repo_dir: &TempRepo, highlight: bool) -> (String, String) {
        let repo = gix::open(&repo_dir.path).unwrap();
        let commit = repo.head().unwrap().peel_to_commit_in_place().unwrap();
        fetch_diff_and_stats(&repo, &commit, None, highlight).unwrap()
    }

    #[test]
    fn text_that_is_not_utf8_is_diffed() {
        let repo_dir = TempRepo::new();
        fs::write(repo_dir.path.join("a.txt"), b"same\ncaf\xe9\n").unwrap();
        git(&repo_dir.path, &["add", "a.txt"]);
        git(&repo_dir.path, &["commit", "-m", "latin-1"]);
        // Both lines read "caf\u{FFFD}", but they differ.
        fs::write(repo_dir.path.join("a.txt"), b"same\ncaf\xe8\n").unwrap();
        git(&repo_dir.path, &["commit", "-am", "another letter"]);

        let (diff, stats) = head_diff(&repo_dir, false);
        assert!(diff.contains(" same\n-caf\u{FFFD}\n+caf\u{FFFD}\n"), "{diff}");
        assert!(stats.contains("1 insertion(+), 1 deletion(-)"), "{stats}");
        assert!(head_diff(&repo_dir, true).0.contains('\u{FFFD}'));
    }

    #[test]
    fn huge_diffs_are_cut_short_except_in_patches() {
        let repo_dir = TempRepo::new();
        let line = "let x = \"<b>\";\n";
        let text = line.repeat(super::MAX_DISPLAY_BYTES / line.len());
        for name in ["a.rs", "b.rs", "c.rs"] {
            fs::write(repo_dir.path.join(name), &text).unwrap();
        }
        git(&repo_dir.path, &["add", "."]);
        git(&repo_dir.path, &["commit", "-m", "generated"]);

        let (diff, stats) = head_diff(&repo_dir, true);
        assert!(diff.len() < 8 * super::MAX_DISPLAY_BYTES, "{}", diff.len());
        assert!(diff.contains("too large to show in full"));
        assert!(!diff.contains("<b>"));
        assert_eq!(
            diff.matches("<span").count(),
            diff.matches("</span>").count()
        );
        // Every file is still listed and counted.
        assert!(stats.contains("c.rs"));
        assert!(stats.contains("3 files changed"));

        let (patch, _) = head_diff(&repo_dir, false);
        assert!(patch.len() > 3 * text.len());
        assert!(!patch.contains("too large"));
    }

    #[test]
    fn small_diffs_are_shown_whole() {
        let repo_dir = TempRepo::new();
        fs::write(repo_dir.path.join("a.rs"), "fn main() {}\n").unwrap();
        git(&repo_dir.path, &["add", "."]);
        git(&repo_dir.path, &["commit", "-m", "small"]);

        let (diff, _) = head_diff(&repo_dir, true);
        assert!(!diff.contains("too large"));
        assert!(diff.contains("highlight"), "{diff}");
    }
    #[test]
    fn archives_have_long_paths_and_links() {
        let repo_dir = TempRepo::new();
        let long_dir = "a-directory-with-quite-a-long-name/".repeat(4);
        let long_name = format!("{}.txt", "x".repeat(150));
        fs::create_dir_all(repo_dir.path.join(&long_dir)).unwrap();
        fs::write(repo_dir.path.join(&long_dir).join("deep.txt"), "deep\n").unwrap();
        fs::write(repo_dir.path.join(&long_name), "long\n").unwrap();
        fs::write(repo_dir.path.join("run.sh"), "#!/bin/sh\n").unwrap();
        std::os::unix::fs::symlink("README.md", repo_dir.path.join("link")).unwrap();
        git(&repo_dir.path, &["add", "."]);
        git(&repo_dir.path, &["update-index", "--chmod=+x", "run.sh"]);
        git(&repo_dir.path, &["commit", "-m", "files"]);

        let repo = gix::open(&repo_dir.path).unwrap();
        let tree = super::find_head(&repo).unwrap().peel_to_tree().unwrap();
        let (res, _recv) = tokio::sync::mpsc::channel(1);
        let mut visitor = PathVisitor::new(ArchivalVisitor {
            repository: &repo,
            res,
            archive: Builder::new(GzEncoder::new(
                BytesMut::new().writer(),
                flate2::Compression::fast(),
            )),
        });
        tree.traverse().breadthfirst(&mut visitor).unwrap();
        let archive = visitor.into_inner().archive;
        let bytes = archive.into_inner().unwrap().finish().unwrap().into_inner();

        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(&bytes[..]));
        let mut entries = std::collections::BTreeMap::new();
        for entry in archive.entries().unwrap() {
            let entry = entry.unwrap();
            assert!(matches!(
                entry.header().as_bytes()[156],
                b'0' | b'2' // a file, a link
            ));
            entries.insert(
                entry.path().unwrap().to_string_lossy().into_owned(),
                (
                    entry.header().mode().unwrap(),
                    entry
                        .link_name()
                        .unwrap()
                        .map(|v| v.to_string_lossy().into_owned()),
                ),
            );
        }

        assert_eq!(entries.len(), 5, "{entries:?}");
        assert_eq!(entries[&format!("{long_dir}deep.txt")], (0o644, None));
        assert_eq!(entries[&long_name], (0o644, None));
        assert_eq!(entries["run.sh"], (0o755, None));
        assert_eq!(entries["link"], (0o777, Some("README.md".into())));
    }

    #[test]
    fn what_is_not_there_is_not_found() {
        let not_found = |error: anyhow::Error| error.downcast_ref::<NotFound>().is_some();

        let empty = TempRepo::new();
        git(&empty.path, &["symbolic-ref", "HEAD", "refs/heads/none"]);
        let repo = gix::open(&empty.path).unwrap();
        assert!(not_found(super::find_head(&repo).unwrap_err()));

        let repo_dir = TempRepo::new();
        git(&repo_dir.path, &["tag", "-a", "ann", "-m", "annotated"]);
        let repo = gix::open(&repo_dir.path).unwrap();
        let commit = super::find_head(&repo).unwrap().peel_to_commit().unwrap();

        let tree = commit.tree_id().unwrap().detach();
        assert!(not_found(super::find_commit(&repo, tree).unwrap_err()));
        let missing = ObjectId::from_str(&"1".repeat(40)).unwrap();
        assert!(not_found(super::find_commit(&repo, missing).unwrap_err()));
        assert!(not_found(
            super::resolve_commit_id(&repo, &"z".repeat(40), true).unwrap_err()
        ));

        let tag = super::find_ref(&repo, "refs/tags/ann").unwrap().id().detach();
        assert_eq!(super::find_commit(&repo, tag).unwrap().id, commit.id);
    }
}
