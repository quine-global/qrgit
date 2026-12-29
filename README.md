# qrgit

A fast, read-only web interface for git repositories, in the style of cgit.

qrgit is Quine Global's fork of [gitore](https://codeberg.org/kallisti5/gitore),
which is a fork of [rgit](https://github.com/w4/rgit). It's written in Rust,
with Axum, [gitoxide](https://github.com/GitoxideLabs/gitoxide), Askama and
RocksDB. See it running at [git.quineglobal.com](https://git.quineglobal.com).

## How it differs from rgit

rgit is a small, quick cgit replacement, and that's still the core of qrgit.
Its last commit was in May 2025, as of December 2026. gitore carried on from
there; we added what a public site with big repositories and constant crawlers
turned out to need.

| | rgit | qrgit |
|---|---|---|
| Memory allocator | the system's | jemalloc (on Linux) |
| Huge files and diffs | highlighted and shown whole | capped, with a link to the raw file or patch |
| Index after a crash | can lose recent writes | goes through a write-ahead log |
| Very long histories | always indexed in full | can be capped per branch and tag |
| A repository taken off the list | shown until the index is deleted | gone at once |
| A repository not indexed yet | looks empty | says so, with a 503 |
| A page that doesn't exist | often a 500 | a 404 |
| Container image | built with Nix | plain Dockerfile on Debian |
| License | WTFPL | MIT |

### Production readiness

We run qrgit in production, for our own public site: about 135 repositories,
from 20,000 to over 100,000 requests an hour, mostly crawlers. These changes
came from running it there:

- **Size limits.** Files over 512 KiB are shown without syntax highlighting,
  and those over 2 MiB only as a link to the raw file. Diffs have the same
  limits, with a link to the whole patch. Without them, one 11.6 MB minified
  file became a 197 MB page and took 1 GB of memory, and one commit became a
  647 MB page that took 21 seconds.
- **A durable index.** rgit skips RocksDB's write-ahead log, so being killed
  loses whatever wasn't flushed yet; branches then said "Branch not found"
  until their next push. qrgit uses the log, and reindexes any branch left in
  that state.
- **Bounded indexing.** Index writes go out in batches of about 64 MiB, and
  `--max-commits-per-ref` caps how much history is indexed. An LLVM mirror
  (610,000 commits, 1,543 branches and tags) had reached 14 GB of memory, and
  a 35 GB index before it was finished.
- **A repository list that's followed.** Every request checks
  `--repository-list`, so a repository that's made private or renamed is gone
  at once, and the next refresh takes only that one out of the index. We used
  to delete the whole index instead, and every repository looked empty for the
  14 minutes it took to rebuild.
- **Honest errors.** A missing file, branch or commit is a 404, and a
  repository that's still being indexed a 503 that says so, so a 500 means a
  real fault.
- **Escaped file names** in commit and diff pages, so a file's name can't run
  a script in the reader's browser.
- **Fewer panics,** mostly gitore's work: mode-only changes, failed syntax
  highlighting, odd dates and SHA-256 object ids no longer cause them. If the
  indexing thread dies, the server stops, so that its supervisor restarts it.

It's still young software. Give it a memory limit and something that restarts
it, and limit how fast crawlers may ask for history pages (see
[Deployment](#deployment)).

### Why jemalloc

Showing a large file makes many short-lived allocations, on many threads. With
glibc's allocator, memory freed after such a burst stayed in its per-thread
arenas instead of going back to the system: four big files opened at once left
2.3 GB behind. On a busy site that adds up until the process is killed.

jemalloc returns unused memory from background threads, about 10 seconds after
it's freed, even when the server is idle. It replaces `malloc` for the whole
process, so RocksDB and tree-sitter's parsers, which are C and C++, use it too.

On our site, memory regularly reached the container's 5 GB limit. In the day
after jemalloc and the file size limit went live together, it mostly stayed
around 0.5 GB and peaked at 2.8 GB. On anything but Linux, qrgit uses the
system's allocator.

### Features

From gitore:

- Line numbers you can link to, and clickable links in commit messages
- Tags shown beside their commits, and correct handling of lightweight tags
- Indexing progress at `/api/scan-status`
- Every option can also be set as an environment variable, but
  `--scan-exclude`

Added here:

- Diffs between any two commits, branches or tags: `/diff?id=<new>&id2=<old>`
- Branch and tag names in `?id=`, not only commit hashes
- Links from a commit's changed files to the files themselves
- Files and folders with spaces, `#` or `?` in their names
- Browsing the files at a tag, and links that stay on the revision you're on
- READMEs found whatever their case (`readme.md`, `Readme.md`)
- Diffs of text that isn't UTF-8
- Snapshots that include long paths and symlinks
- A repository list that fits on a phone
- `--scan-exclude`, to leave repositories out by pattern

Several of these are based on [rszyma](https://github.com/rszyma)'s fork of rgit.

## Running it

qrgit serves **bare** repositories, and finds them recursively.

With Docker (or Podman):

```shell
docker build -t qrgit .
docker run -p 8000:8000 --memory 5g --restart unless-stopped \
  -v /path/to/repos:/git:ro -v qrgit-index:/index \
  qrgit --scan-path /git --db-store /index/qrgit.db --bind-address '[::]:8000'
```

From source, with Rust, clang and libclang installed (and git, which serves
clones):

```shell
cargo install --path .
qrgit --scan-path /path/to/repos --db-store /tmp/qrgit.db
```

It listens on `[::1]:8080` unless told otherwise.

### Options

| Option | Variable | |
|---|---|---|
| `--scan-path` | `SCAN_PATH` | Where the repositories are |
| `--db-store` | `DB_STORE` | Where to keep the index. It's rebuilt if it's lost |
| `--bind-address` | `BIND_ADDRESS` | Address and port (default `[::1]:8080`) |
| `--repository-list` | `REPOSITORY_LIST` | A file naming the only repositories to show, one per line, relative to the scan path. A repository taken off it is gone at once, and leaves the index at the next refresh; replace the file in one go (write another, rename it) |
| `--scan-exclude` | | Leave out repositories matching this pattern; repeatable |
| `--max-commits-per-ref` | `MAX_COMMITS_PER_REF` | Index only each branch's and tag's newest commits (default: all) |
| `--refresh-interval` | `REFRESH_INTERVAL` | How often to look for changes, or `never` (default 5 minutes) |
| `--request-timeout` | `REQUEST_TIMEOUT` | Default 10 seconds |
| `--bug-tracker-prefix` | `BUG_TRACKER_PREFIX` | Turns `#123` into a link to your bug tracker |

### Each repository's settings

These go in the bare repository itself:

- **Description:** the file `description`.
- **Owner:** in the file `config`:

  ```ini
  [gitweb]
      owner = "Al Gorithm"
  ```

- **Cloning:** an empty file named `git-daemon-export-ok` allows `git clone`
  over HTTP. Without it, git answers "Repository not exported".

### Deployment

Crawlers are the main load on a public site. History pages (`/commit`, `/log`,
`/diff`, `/patch`, and anything with `?id=` or `?h=`) cost the most, and not
every crawler obeys robots.txt. Limit how fast those pages can be requested in
your reverse proxy, or put [Anubis](https://anubis.techaro.lol) in front.

## Troubleshooting

- **"… is not owned by the current user", or clones fail with a 500:** run
  qrgit as the user that owns the repositories, or set git's `safe.directory`.
- **A new repository doesn't appear:** it needs at least one commit, and shows
  up after the next refresh.

## License

[MIT](LICENSE), like gitore. rgit, which both are based on, is by Jordan Doyle
and released under the
[WTFPL](https://github.com/w4/rgit/blob/main/LICENSE).
