use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use git2::{Commit, DiffOptions, Error, ErrorCode, Repository};

/// Opens the repository, work tree and index that a `git` child in this environment
/// resolves: `GIT_DIR`, `GIT_WORK_TREE`, `GIT_INDEX_FILE` and the cwd.
pub fn open_repository() -> Result<Repository, Error> {
    apply_work_tree(
        Repository::open_from_env()?,
        std::env::var_os("GIT_WORK_TREE"),
    )
}

/// libgit2 ignores `GIT_WORK_TREE` when `core.bare` is true, while git lets it override
/// (the bare-repo dotfiles setup). Attach it without touching the repository config.
fn apply_work_tree(repo: Repository, work_tree: Option<OsString>) -> Result<Repository, Error> {
    if let (true, Some(work_tree)) = (repo.is_bare(), work_tree) {
        repo.set_workdir(Path::new(&work_tree), false)?;
    }
    Ok(repo)
}

/// Gets a formatted diff from the git repository.
pub fn get_pretty_diff(repo: &Repository, context_lines: u32) -> Result<String, Error> {
    let mut output = String::new();
    let index = repo.index()?;
    let head_tree = head_commit(repo)?.map(|commit| commit.tree()).transpose()?;

    let mut diff_options = DiffOptions::new();
    diff_options
        .context_lines(context_lines)
        .interhunk_lines(3)
        .id_abbrev(40)
        .ignore_whitespace(false)
        .patience(true)
        .minimal(true);

    let diff =
        repo.diff_tree_to_index(head_tree.as_ref(), Some(&index), Some(&mut diff_options))?;
    // Checking the staged diff avoids a status scan of the whole work tree. Unresolved
    // conflicts are not staged changes.
    if diff
        .deltas()
        .all(|delta| delta.status() == git2::Delta::Conflicted)
    {
        log::warn!("No changes added");
        return Err(Error::from_str("No changes added"));
    }

    let mut current_file: Option<PathBuf> = None;
    // Where the current delta's lines start in `output`, so a binary delta can be rolled back.
    let mut delta_start = 0;
    let mut binary = false;

    diff.print(git2::DiffFormat::Patch, |delta, _hunk, line| {
        // 'F' opens every delta; a typechange is two deltas with the same path.
        if line.origin() == 'F' {
            binary = false;
            if let Some(path) = delta.new_file().path() {
                if current_file.as_deref() != Some(path) {
                    output.push_str(&format!("\npath: {}\n", path.display()));
                    current_file = Some(path.to_path_buf());
                }
            }
            delta_start = output.len();
            return true;
        }
        if binary {
            return true;
        }
        let is_binary = match line.origin() {
            '+' | '-' | ' ' => match std::str::from_utf8(line.content()) {
                Ok(text) => {
                    output.push(line.origin());
                    output.push(' ');
                    output.push_str(text);
                    false
                }
                // libgit2 only flags files with NUL bytes; other non-UTF-8 content is binary too.
                Err(_) => true,
            },
            'B' => true,
            _ => false,
        };
        if is_binary {
            binary = true;
            output.truncate(delta_start);
            output.push_str("(binary file, contents omitted)\n");
        }
        true
    })?;

    Ok(output)
}

/// Commits the staged changes with `git commit --edit`, starting from `draft`.
///
/// Git owns the whole flow: hooks, editor choice, message cleanup and signing.
/// The draft goes to `COMMIT_EDITMSG` first. Git reads it from there and overwrites it
/// only after pre-commit passes, so on any failure the file holds the latest message.
///
/// The child inherits cwd and `GIT_*` env, so it resolves the same repository as
/// [`open_repository`].
pub fn commit_with_editor(
    repo: &Repository,
    draft: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    run_commit(Command::new("git"), repo, draft)
}

fn run_commit(
    mut git: Command,
    repo: &Repository,
    draft: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let message_path = repo.path().join("COMMIT_EDITMSG");
    std::fs::write(&message_path, draft)?;

    // stdio is inherited for the editor, pinentry and hook output.
    let status = git
        .args(["commit", "--quiet", "--edit", "--file"])
        .arg(&message_path)
        .spawn()
        .and_then(|mut child| {
            // Like git while its editor runs: Ctrl-C is for the editor and git to handle.
            // Dying here would hand the terminal back to the shell while they still run.
            #[cfg(unix)]
            let _interrupts_ignored = IgnoreInterrupts::new();
            child.wait()
        });
    let failure = match status {
        Ok(status) if status.success() => return Ok(()),
        Ok(status) => format!("git commit failed with {status}"),
        Err(error) => format!("Cannot run git: {error}"),
    };
    Err(format!(
        "{failure}. The last saved message is in {}; retry with \
         `git commit -e -F \"$(git rev-parse --git-path COMMIT_EDITMSG)\"`.",
        message_path.display()
    )
    .into())
}

/// Ignores SIGINT and SIGQUIT until dropped. Create it only after spawning the child:
/// an ignored disposition survives exec, so the child would inherit it.
#[cfg(unix)]
struct IgnoreInterrupts {
    previous_int: libc::sighandler_t,
    previous_quit: libc::sighandler_t,
}

#[cfg(unix)]
impl IgnoreInterrupts {
    fn new() -> Self {
        // SAFETY: SIG_IGN installs no handler code; the previous dispositions are restored on drop.
        unsafe {
            Self {
                previous_int: libc::signal(libc::SIGINT, libc::SIG_IGN),
                previous_quit: libc::signal(libc::SIGQUIT, libc::SIG_IGN),
            }
        }
    }
}

#[cfg(unix)]
impl Drop for IgnoreInterrupts {
    fn drop(&mut self) {
        // SAFETY: restores the dispositions returned by `signal` in `new`.
        unsafe {
            libc::signal(libc::SIGINT, self.previous_int);
            libc::signal(libc::SIGQUIT, self.previous_quit);
        }
    }
}

/// Returns the HEAD commit, or `None` when HEAD points at a branch with no commits yet.
fn head_commit(repo: &Repository) -> Result<Option<Commit<'_>>, Error> {
    match repo.head() {
        Ok(head) => head.peel_to_commit().map(Some),
        Err(error) if error.code() == ErrorCode::UnbornBranch => Ok(None),
        Err(error) => Err(error),
    }
}

/// Returns up to ten recent non-merge commit messages for style examples.
pub fn get_commit_history(repo: &Repository) -> Result<Vec<String>, Error> {
    const MAX_COMMITS: usize = 10;
    const MAX_TRAVERSED_COMMITS: usize = 100;

    let Some(head) = head_commit(repo)? else {
        return Ok(Vec::new());
    };
    let mut revwalk = repo.revwalk()?;
    revwalk.push(head.id())?;
    revwalk.set_sorting(git2::Sort::TIME)?;

    let mut commits = Vec::with_capacity(MAX_COMMITS);
    for oid_result in revwalk.take(MAX_TRAVERSED_COMMITS) {
        let commit = repo.find_commit(oid_result?)?;
        if commit.parent_count() > 1 {
            continue;
        }
        if let Some(message) = commit.message() {
            commits.push(message.to_string());
        }
        if commits.len() == MAX_COMMITS {
            break;
        }
    }

    Ok(commits)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use git2::{Commit, Repository, Signature};
    use tempfile::tempdir;

    use super::*;

    fn configure_identity(repo: &Repository) {
        let mut config = repo.config().unwrap();
        config.set_str("user.name", "Test User").unwrap();
        config.set_str("user.email", "test@example.com").unwrap();
    }

    /// `git` bound to `repo` and isolated from the caller: every inherited `GIT_*` variable
    /// is dropped (a pre-commit hook running `cargo test` exports `GIT_INDEX_FILE`), and
    /// system and global config are ignored. git runs `editor` through the shell with the
    /// message path appended.
    fn isolated_git(repo: &Repository, editor: &str) -> Command {
        let mut git = Command::new("git");
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("GIT_") {
                git.env_remove(name);
            }
        }
        git.current_dir(repo.workdir().unwrap())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_EDITOR", editor);
        git
    }

    fn stage_file(repo: &Repository, name: &str, content: &str) {
        fs::write(repo.workdir().unwrap().join(name), content).unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new(name)).unwrap();
        index.write().unwrap();
    }

    #[cfg(unix)]
    fn write_executable(path: &Path, script: &str) {
        use std::os::unix::fs::PermissionsExt;

        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, script).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn signature() -> Signature<'static> {
        Signature::now("Test User", "test@example.com").unwrap()
    }

    fn commit_file(
        repo: &Repository,
        name: &str,
        content: &str,
        parents: &[&Commit<'_>],
    ) -> git2::Oid {
        let workdir = repo.workdir().unwrap();
        fs::write(workdir.join(name), content).unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new(name)).unwrap();
        index.write().unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let signature = signature();
        repo.commit(
            None,
            &signature,
            &signature,
            &format!("test: add {name}"),
            &tree,
            parents,
        )
        .unwrap()
    }

    #[test]
    fn unstaged_and_untracked_changes_are_not_staged() {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        let oid = commit_file(&repo, "tracked.txt", "v1\n", &[]);
        repo.set_head_detached(oid).unwrap();
        fs::write(temp.path().join("tracked.txt"), "v2\n").unwrap();
        fs::write(temp.path().join("untracked.txt"), "new\n").unwrap();

        let err = get_pretty_diff(&repo, 3).unwrap_err();

        assert_eq!(err.message(), "No changes added");
    }

    #[test]
    fn git_work_tree_attaches_to_a_bare_repository() {
        let temp = tempdir().unwrap();
        let work_tree = temp.path().join("home");
        fs::create_dir(&work_tree).unwrap();
        let bare = Repository::init_bare(temp.path().join("cfg.git")).unwrap();

        let repo = apply_work_tree(bare, Some(work_tree.into_os_string())).unwrap();
        stage_file(&repo, ".bashrc", "alias ll='ls -l'\n");

        assert!(!repo.is_bare());
        assert!(get_pretty_diff(&repo, 3).unwrap().contains("alias ll"));
        let config = repo.config().unwrap().snapshot().unwrap();
        assert!(config.get_bool("core.bare").unwrap());
    }

    #[test]
    fn unborn_repositories_have_empty_history() {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();

        assert!(get_commit_history(&repo).unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn first_commit_uses_the_staged_diff_and_the_edited_message() {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        configure_identity(&repo);
        stage_file(&repo, "first.txt", "first commit\n");
        fs::write(temp.path().join("untracked.txt"), "untracked\n").unwrap();

        assert!(get_pretty_diff(&repo, 3).unwrap().contains("first commit"));
        // The editor fails unless git handed it the draft.
        run_commit(
            isolated_git(
                &repo,
                "grep -qx 'feat: draft' \"$1\" && printf 'fix: edited\\n\\n# dropped\\n' >",
            ),
            &repo,
            "feat: draft",
        )
        .unwrap();

        let commit = repo.head().unwrap().peel_to_commit().unwrap();
        assert_eq!(commit.parent_count(), 0);
        assert_eq!(get_commit_history(&repo).unwrap(), vec!["fix: edited\n"]);
    }

    #[cfg(unix)]
    #[test]
    fn pre_commit_failure_keeps_the_draft_in_commit_editmsg() {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        configure_identity(&repo);
        write_executable(&repo.path().join("hooks/pre-commit"), "#!/bin/sh\nexit 1\n");
        stage_file(&repo, "a.txt", "a\n");

        let err = run_commit(
            isolated_git(&repo, "printf 'fix: edited\\n' >"),
            &repo,
            "feat: draft\n",
        )
        .unwrap_err();

        assert!(err.to_string().contains("COMMIT_EDITMSG"), "{err}");
        assert_eq!(
            fs::read_to_string(repo.path().join("COMMIT_EDITMSG")).unwrap(),
            "feat: draft\n"
        );
        assert!(head_commit(&repo).unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn ctrl_c_while_the_editor_runs_does_not_kill_madcommit() {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        configure_identity(&repo);
        stage_file(&repo, "a.txt", "a\n");
        // A terminal Ctrl-C reaches the whole foreground group; the editor ignores it.
        let editor = format!(
            "kill -INT {} && printf 'fix: edited\\n' >",
            std::process::id()
        );

        run_commit(isolated_git(&repo, &editor), &repo, "feat: draft\n").unwrap();

        let commit = repo.head().unwrap().peel_to_commit().unwrap();
        assert_eq!(commit.message(), Some("fix: edited\n"));
    }

    #[cfg(unix)]
    #[test]
    fn commit_is_signed_when_gpgsign_is_enabled() {
        let temp = tempdir().unwrap();
        let workdir = temp.path().join("repo");
        let repo = Repository::init(&workdir).unwrap();
        // Fake gpg: git checks stderr for SIG_CREATED and stores stdout as the signature.
        let fake_gpg = temp.path().join("fake-gpg");
        write_executable(
            &fake_gpg,
            "#!/bin/sh\ncat >/dev/null\n\
             echo '[GNUPG:] SIG_CREATED ' >&2\n\
             printf -- '-----BEGIN PGP SIGNATURE-----\\nfake\\n-----END PGP SIGNATURE-----\\n'\n",
        );
        configure_identity(&repo);
        let mut config = repo.config().unwrap();
        config.set_bool("commit.gpgsign", true).unwrap();
        config.set_str("gpg.format", "openpgp").unwrap();
        config
            .set_str("gpg.program", fake_gpg.to_str().unwrap())
            .unwrap();
        stage_file(&repo, "a.txt", "a\n");

        run_commit(isolated_git(&repo, "true"), &repo, "feat: signed\n").unwrap();

        let commit = repo.head().unwrap().peel_to_commit().unwrap();
        let (signature, _) = repo.extract_signature(&commit.id(), None).unwrap();
        assert!(signature.as_str().unwrap().contains("fake"));
    }

    #[test]
    fn history_skips_merge_commits() {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        let first = commit_file(&repo, "first.txt", "first", &[]);
        let first_commit = repo.find_commit(first).unwrap();
        let second = commit_file(&repo, "second.txt", "second", &[&first_commit]);
        let second_commit = repo.find_commit(second).unwrap();
        let side = commit_file(&repo, "side.txt", "side", &[&first_commit]);
        let side_commit = repo.find_commit(side).unwrap();

        let merge = commit_file(&repo, "merge.txt", "merge", &[&second_commit, &side_commit]);
        repo.reference("refs/heads/master", merge, true, "test merge")
            .unwrap();
        repo.set_head("refs/heads/master").unwrap();

        let history = get_commit_history(&repo).unwrap();
        assert_eq!(history.len(), 3);
        assert!(history.iter().all(|message| !message.contains("merge")));
    }

    #[test]
    fn binary_files_are_listed_without_contents() {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        let files: [(&str, &[u8]); 3] = [
            ("text.txt", b"hello\n"),
            ("nul.dat", b"PNG\0\0data\n"),
            ("latin1.txt", b"caf\xe9\xff\xfe\n"),
        ];
        let mut index = repo.index().unwrap();
        for (name, content) in files {
            fs::write(temp.path().join(name), content).unwrap();
            index.add_path(Path::new(name)).unwrap();
        }
        index.write().unwrap();

        let diff = get_pretty_diff(&repo, 3).unwrap();
        assert_eq!(
            diff,
            "\npath: latin1.txt\n(binary file, contents omitted)\n\
             \npath: nul.dat\n(binary file, contents omitted)\n\
             \npath: text.txt\n+ hello\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn binary_flag_does_not_leak_into_typechange_of_same_path() {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        let oid = commit_file(&repo, "x", "\0", &[]);
        repo.set_head_detached(oid).unwrap();
        fs::remove_file(temp.path().join("x")).unwrap();
        std::os::unix::fs::symlink("target", temp.path().join("x")).unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("x")).unwrap();
        index.write().unwrap();

        assert_eq!(
            get_pretty_diff(&repo, 3).unwrap(),
            "\npath: x\n(binary file, contents omitted)\n+ target"
        );
    }
}
