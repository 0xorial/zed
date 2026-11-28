//! Total size of the files below a directory, read from disk on request.
//!
//! The worktree's own entries cannot answer this: directories it has not
//! loaded (git-ignored ones such as `node_modules`) have no entries.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::SeqCst},
    },
};

use anyhow::{Context as _, Result};
use fs::Fs;
use futures::StreamExt as _;
use gpui::{App, AppContext as _, Task};
use rpc::proto;
use util::rel_path::RelPath;

use crate::Worktree;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DirectorySize {
    /// Sum of the lengths of the regular files below the directory. Symbolic
    /// links are not followed and count as nothing.
    pub bytes: u64,
    /// Files and directories below it that could not be read; their sizes are
    /// missing from `bytes`.
    pub unreadable_entries: u64,
}

impl DirectorySize {
    pub fn from_proto(response: proto::GetDirectorySizeResponse) -> Self {
        Self {
            bytes: response.bytes,
            unreadable_entries: response.unreadable_entries,
        }
    }

    pub fn to_proto(self) -> proto::GetDirectorySizeResponse {
        proto::GetDirectorySizeResponse {
            bytes: self.bytes,
            unreadable_entries: self.unreadable_entries,
        }
    }
}

/// Identifies one remote calculation so that it can be cancelled.
static NEXT_OPERATION_ID: AtomicU64 = AtomicU64::new(1);

impl Worktree {
    /// Walks the directory at `path` on the machine that holds the worktree
    /// and sums its files. Dropping the task stops the walk; for a remote
    /// worktree it also tells the host to stop.
    pub fn directory_size(&self, path: Arc<RelPath>, cx: &App) -> Task<Result<DirectorySize>> {
        match self {
            Worktree::Local(this) => {
                let fs = this.fs.clone();
                let abs_path = this.absolutize(&path);
                cx.background_spawn(async move { directory_size_on_disk(fs, abs_path).await })
            }
            Worktree::Remote(this) => {
                let client = this.client.clone();
                let project_id = this.project_id;
                let operation_id = NEXT_OPERATION_ID.fetch_add(1, SeqCst);
                let request = client.request(proto::GetDirectorySize {
                    project_id,
                    worktree_id: self.id().to_proto(),
                    path: path.as_unix_str().to_owned(),
                    operation_id,
                });
                cx.background_spawn(async move {
                    // Runs when the task is dropped before the answer arrives.
                    let cancel_on_host = util::defer(move || {
                        if let Err(error) = client.send(proto::CancelDirectorySize {
                            project_id,
                            operation_id,
                        }) {
                            log::warn!(
                                "directory size of {path:?}: cancelling operation \
                                 {operation_id} on the host: {error:#}"
                            );
                        }
                    });
                    let response = request.await;
                    cancel_on_host.abort();
                    Ok(DirectorySize::from_proto(response?))
                })
            }
        }
    }
}

/// Fails only when `root` itself cannot be listed; anything unreadable below
/// it is counted in `unreadable_entries` and logged.
pub async fn directory_size_on_disk(fs: Arc<dyn Fs>, root: PathBuf) -> Result<DirectorySize> {
    let mut size = DirectorySize::default();
    let mut directories = vec![root.clone()];
    while let Some(directory) = directories.pop() {
        let mut children = match fs.read_dir(&directory).await {
            Ok(children) => children,
            Err(error) if directory == root => {
                return Err(error).with_context(|| format!("listing {root:?}"));
            }
            Err(error) => {
                unreadable(&mut size, &root, &directory, &error);
                continue;
            }
        };
        while let Some(child) = children.next().await {
            let child = match child {
                Ok(child) => child,
                Err(error) => {
                    unreadable(&mut size, &root, &directory, &error);
                    continue;
                }
            };
            match fs.metadata(&child).await {
                // Deleted between the listing and now.
                Ok(None) => {}
                Ok(Some(metadata)) if metadata.is_symlink => {}
                Ok(Some(metadata)) if metadata.is_dir => directories.push(child),
                Ok(Some(metadata)) => size.bytes += metadata.len,
                Err(error) => unreadable(&mut size, &root, &child, &error),
            }
        }
    }
    Ok(size)
}

fn unreadable(size: &mut DirectorySize, root: &Path, path: &Path, error: &anyhow::Error) {
    size.unreadable_entries += 1;
    log::warn!("directory size of {root:?}: {path:?} not counted: {error:#}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::FakeFs;
    use gpui::TestAppContext;
    use serde_json::json;

    #[gpui::test]
    async fn sums_files_below_a_directory_without_following_symlinks(cx: &mut TestAppContext) {
        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            "/root",
            json!({
                "project": {
                    "a.txt": "12345",
                    "nested": { "b.txt": "123", "deeper": { "c.txt": "1" } },
                    "empty": {},
                },
                "outside": { "big.txt": "1234567890" },
            }),
        )
        .await;
        // A link out of the directory must not add what it points at.
        fs.insert_symlink("/root/project/link", PathBuf::from("/root/outside"))
            .await;

        let size = directory_size_on_disk(fs.clone(), PathBuf::from("/root/project"))
            .await
            .unwrap();
        assert_eq!(
            size,
            DirectorySize {
                bytes: 9,
                unreadable_entries: 0
            }
        );

        // A directory that cannot be listed is an error, not a size of zero.
        assert!(
            directory_size_on_disk(fs, PathBuf::from("/root/missing"))
                .await
                .is_err()
        );
    }
}
