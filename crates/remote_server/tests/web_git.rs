use anyhow::{Context as _, Result, bail, ensure};
use futures::AsyncWriteExt as _;
use proto::{Envelope, REMOTE_SERVER_PROJECT_ID, envelope::Payload};
use remote::protocol::{read_message, write_message};
use smol::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::{collections::VecDeque, path::Path, time::Duration};

#[test]
fn web_git_reads_a_checkout_and_linked_worktree() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let checkout = directory.path().join("checkout");
    let linked = directory.path().join("linked");
    std::fs::create_dir(&checkout)?;
    std::fs::write(
        directory.path().join("system.gitconfig"),
        "[core]\n\tautocrlf = true\n[include]\n\tpath = included.gitconfig\n",
    )?;
    std::fs::write(
        directory.path().join("included.gitconfig"),
        "[core]\n\tautocrlf = false\n",
    )?;
    std::fs::write(directory.path().join("global.gitconfig"), "")?;

    git(&checkout, &["init", "--quiet"])?;
    std::fs::write(checkout.join("tracked.txt"), "first\n")?;
    std::fs::write(checkout.join("clean-crlf.txt"), "clean\r\nunchanged\r\n")?;
    git(&checkout, &["add", "tracked.txt", "clean-crlf.txt"])?;
    git(&checkout, &["commit", "--quiet", "-m", "Initial commit"])?;
    std::fs::write(checkout.join("tracked.txt"), "committed\n")?;
    git(&checkout, &["commit", "--quiet", "-am", "Update the file"])?;
    git(
        &checkout,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "linked-branch",
            linked.to_str().context("UTF-8 worktree")?,
            "HEAD",
        ],
    )?;
    let head = git(&checkout, &["rev-parse", "HEAD"])?;
    let blob = git(&checkout, &["rev-parse", "HEAD:tracked.txt"])?;
    assert_eq!(
        git(&checkout, &["show", "HEAD:clean-crlf.txt"])?,
        "clean\nunchanged"
    );

    for worktree in [&checkout, &linked] {
        assert_eq!(
            std::fs::read_to_string(worktree.join("clean-crlf.txt"))?,
            "clean\r\nunchanged\r\n"
        );
        std::fs::write(worktree.join("tracked.txt"), "staged\n")?;
        git(worktree, &["add", "tracked.txt"])?;
        std::fs::write(worktree.join("tracked.txt"), "unstaged\r\n")?;
        smol::block_on(smol::future::or(
            verify_git(worktree, directory.path(), &head, &blob),
            async {
                smol::Timer::after(Duration::from_secs(45)).await;
                bail!("Timed out reading Git through Web remote-server for {worktree:?}")
            },
        ))?;
        assert_eq!(
            std::fs::read_to_string(worktree.join("tracked.txt"))?,
            "unstaged\r\n"
        );
        assert_eq!(git(worktree, &["show", ":tracked.txt"])?, "staged");
    }
    Ok(())
}

fn git(worktree: &Path, args: &[&str]) -> Result<String> {
    let output = util::command::new_std_command("git")
        .current_dir(worktree)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .args([
            "-c",
            "user.name=Web Git test",
            "-c",
            "user.email=git-test@example.invalid",
            "-c",
            "core.hooksPath=.web-git-test-no-hooks",
            "-c",
            "core.autocrlf=true",
            "-c",
            "commit.gpgSign=false",
        ])
        .args(args)
        .output()?;
    ensure!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim_end().to_owned())
}

struct WebServer {
    _child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
    message_buffer: Vec<u8>,
    next_id: u32,
    notifications: VecDeque<Envelope>,
}

impl WebServer {
    fn open(worktree: &Path, fixture_dir: &Path) -> Result<Self> {
        let temp_dir = fixture_dir.join("server-temp");
        std::fs::create_dir_all(&temp_dir)?;
        let mut child = Command::new(env!("CARGO_BIN_EXE_code-server"))
            .arg("web")
            .arg("--workspace-root")
            .arg(worktree)
            .current_dir(worktree)
            .env(
                "ZED_REMOTE_SERVER_DATA_DIR",
                fixture_dir.join("server-state"),
            )
            .env("GIT_CONFIG_SYSTEM", fixture_dir.join("system.gitconfig"))
            .env("GIT_CONFIG_GLOBAL", fixture_dir.join("global.gitconfig"))
            .env("TEMP", &temp_dir)
            .env("TMP", &temp_dir)
            .env("TMPDIR", temp_dir)
            .env_remove("GIT_CONFIG_NOSYSTEM")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        Ok(Self {
            stdin: child.stdin.take().context("Missing remote-server stdin")?,
            stdout: child
                .stdout
                .take()
                .context("Missing remote-server stdout")?,
            _child: child,
            message_buffer: Vec::new(),
            next_id: 1,
            notifications: VecDeque::new(),
        })
    }

    async fn read(&mut self) -> Result<Envelope> {
        match self.notifications.pop_front() {
            Some(envelope) => Ok(envelope),
            None => read_message(&mut self.stdout, &mut self.message_buffer).await,
        }
    }

    async fn request(&mut self, payload: Payload) -> Result<Payload> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(Envelope {
            id,
            payload: Some(payload),
            ..Default::default()
        })
        .await?;
        loop {
            let envelope = read_message(&mut self.stdout, &mut self.message_buffer).await?;
            if envelope.responding_to == Some(id) {
                return envelope
                    .payload
                    .context("Missing remote-server response payload");
            }
            if matches!(envelope.payload, Some(Payload::AllocateWorktreeId(_))) {
                let response_id = self.next_id;
                self.next_id += 1;
                self.send(Envelope {
                    id: response_id,
                    responding_to: Some(envelope.id),
                    payload: Some(Payload::AllocateWorktreeIdResponse(
                        proto::AllocateWorktreeIdResponse { worktree_id: 1 },
                    )),
                    ..Default::default()
                })
                .await?;
            } else {
                self.notifications.push_back(envelope);
            }
        }
    }

    async fn send(&mut self, message: Envelope) -> Result<()> {
        write_message(&mut self.stdin, &mut self.message_buffer, message).await?;
        self.stdin.flush().await?;
        Ok(())
    }
}

async fn verify_git(worktree: &Path, fixture_dir: &Path, head: &str, blob: &str) -> Result<()> {
    let mut server = WebServer::open(worktree, fixture_dir)?;
    let project_id = REMOTE_SERVER_PROJECT_ID;
    let response = server
        .request(Payload::AddWorktree(proto::AddWorktree {
            project_id,
            path: worktree.to_str().context("UTF-8 checkout")?.to_owned(),
            visible: true,
            directory_pages: true,
        }))
        .await?;
    let Payload::AddWorktreeResponse(opened_worktree) = response else {
        bail!("Expected an opened worktree, got {response:?}");
    };
    let expected_branch = git(worktree, &["symbolic-ref", "HEAD"])?;
    let expected_common_dir = git(worktree, &["rev-parse", "--git-common-dir"])?;
    let expected_common_dir = worktree.join(expected_common_dir).canonicalize()?;
    let common_dir = opened_worktree
        .root_repo_common_dir
        .as_deref()
        .context("Expected real Git metadata for the opened worktree")?;
    assert_eq!(Path::new(common_dir).canonicalize()?, expected_common_dir);
    assert_eq!(
        opened_worktree.root_repo_is_linked_worktree,
        expected_branch == "refs/heads/linked-branch",
    );
    server
        .send(Envelope {
            payload: Some(Payload::SetBrowserProjectView(
                proto::SetBrowserProjectView {
                    project_id,
                    git: Some(true),
                    diagnostics: None,
                },
            )),
            ..Default::default()
        })
        .await?;
    let crlf_status = git(
        worktree,
        &[
            "-c",
            "core.autocrlf=false",
            "status",
            "--porcelain",
            "--",
            "clean-crlf.txt",
        ],
    )?;
    let repository_id = loop {
        if let Some(Payload::UpdateRepository(update)) = server.read().await?.payload {
            let Some(tracked) = update
                .updated_statuses
                .iter()
                .find(|status| status.repo_path == "tracked.txt")
            else {
                continue;
            };
            assert_eq!(
                update
                    .updated_statuses
                    .iter()
                    .any(|status| status.repo_path == "clean-crlf.txt"),
                !crlf_status.is_empty(),
                "Zed Web and native Git disagree about line endings in {worktree:?}"
            );
            assert_eq!(tracked.unstaged_diff_stat_added, Some(1));
            assert_eq!(tracked.unstaged_diff_stat_deleted, Some(1));
            assert_eq!(
                update
                    .branch_summary
                    .as_ref()
                    .map(|branch| branch.ref_name.as_str()),
                Some(expected_branch.as_str()),
            );
            assert_eq!(
                update
                    .head_commit_details
                    .as_ref()
                    .map(|commit| commit.sha.as_str()),
                Some(head)
            );
            break update.id;
        }
    };

    let response = server
        .request(Payload::GetInitialGraphData(proto::GetInitialGraphData {
            project_id,
            repository_id,
            log_source: Some(proto::GitLogSource {
                source: Some(proto::git_log_source::Source::Sha(head.to_owned())),
            }),
            log_order: proto::get_initial_graph_data::LogOrder::DateOrder as i32,
        }))
        .await?;
    let Payload::GetInitialGraphDataResponse(graph) = response else {
        bail!("Expected commit history, got {response:?}");
    };
    assert!(graph.commits.iter().any(|commit| commit.sha == head));
    assert!(
        !std::fs::read_dir(fixture_dir.join("server-temp"))?.any(|entry| {
            entry.is_ok_and(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("zed-web-git-")
            })
        }),
        "Git queries created a private working copy"
    );

    match server
        .request(Payload::GetCommitData(proto::GetCommitData {
            project_id,
            repository_id,
            shas: vec![blob.to_owned()],
        }))
        .await?
    {
        Payload::Error(_) => {}
        Payload::GetCommitDataResponse(details) if details.commits.is_empty() => {}
        response => bail!("Expected non-commit data to be unavailable, got {response:?}"),
    }

    let response = server
        .request(Payload::GetCommitData(proto::GetCommitData {
            project_id,
            repository_id,
            shas: vec![head.to_owned()],
        }))
        .await?;
    let Payload::GetCommitDataResponse(details) = response else {
        bail!("Expected commit details, got {response:?}");
    };
    assert_eq!(
        details
            .commits
            .first()
            .context("Missing HEAD commit")?
            .subject,
        "Update the file"
    );

    let response = server
        .request(Payload::LoadCommitDiff(proto::LoadCommitDiff {
            project_id,
            repository_id,
            commit: head.to_owned(),
            ignore_shallow_boundary: false,
        }))
        .await?;
    let Payload::LoadCommitDiffResponse(diff) = response else {
        bail!("Expected a historical diff, got {response:?}");
    };
    let file = diff
        .files
        .iter()
        .find(|file| file.path == "tracked.txt")
        .context("Missing changed file")?;
    assert_eq!(file.old_text.as_deref(), Some("first\n"));
    assert_eq!(file.new_text.as_deref(), Some("committed\n"));

    let response = server
        .request(Payload::OpenBufferByPath(proto::OpenBufferByPath {
            project_id,
            worktree_id: opened_worktree.worktree_id,
            path: "tracked.txt".into(),
        }))
        .await?;
    let Payload::OpenBufferResponse(buffer) = response else {
        bail!("Expected an open file, got {response:?}");
    };
    let response = server
        .request(Payload::OpenUnstagedDiff(proto::OpenUnstagedDiff {
            project_id,
            buffer_id: buffer.buffer_id,
        }))
        .await?;
    let Payload::OpenUnstagedDiffResponse(diff) = response else {
        bail!("Expected an unstaged diff, got {response:?}");
    };
    assert_eq!(diff.staged_text.as_deref(), Some("staged\n"));

    let response = server
        .request(Payload::OpenUncommittedDiff(proto::OpenUncommittedDiff {
            project_id,
            buffer_id: buffer.buffer_id,
        }))
        .await?;
    let Payload::OpenUncommittedDiffResponse(diff) = response else {
        bail!("Expected an uncommitted diff, got {response:?}");
    };
    assert_eq!(diff.staged_text.as_deref(), Some("staged\n"));
    assert_eq!(diff.committed_text.as_deref(), Some("committed\n"));

    let response = server
        .request(Payload::GitReset(proto::GitReset {
            project_id,
            repository_id,
            commit: head.to_owned(),
            mode: proto::git_reset::ResetMode::Mixed as i32,
        }))
        .await?;
    let Payload::Error(error) = response else {
        bail!("Expected Git mutation to be rejected, got {response:?}");
    };
    assert_eq!(error.code, proto::ErrorCode::Forbidden as i32);

    std::fs::write(worktree.join("new.txt"), "New working-tree file\n")?;
    loop {
        if let Some(Payload::UpdateRepository(update)) = server.read().await?.payload
            && update.id == repository_id
            && update
                .updated_statuses
                .iter()
                .any(|status| status.repo_path == "new.txt")
        {
            break;
        }
    }

    let next_branch = format!(
        "{}-updated",
        expected_branch.trim_start_matches("refs/heads/")
    );
    git(worktree, &["switch", "-c", &next_branch])?;
    let next_ref = format!("refs/heads/{next_branch}");
    loop {
        if let Some(Payload::UpdateRepository(update)) = server.read().await?.payload
            && update.id == repository_id
            && update
                .branch_summary
                .is_some_and(|branch| branch.ref_name == next_ref)
        {
            break;
        }
    }
    Ok(())
}
