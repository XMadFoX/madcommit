# madcommit

madcommit reads your staged diff, generates a commit message with OpenAI-compatible API, optionally opens it in your editor, and commits. The built-in prompt asks for [Conventional Commits](https://www.conventionalcommits.org/). A [custom template](#templates) can ask for any other format.

```console
$ git add src/todo
$ madcommit -o plain
feat(todo): add toggle and JSON export

- Add Store.toggle to flip an item's done state
- Add export module that writes the list as JSON
```

The output above is an example. What you get depends on the model and the template.

## Installation

With Cargo:

```sh
cargo install --locked --git https://github.com/XMadFoX/madcommit
```

On Linux the build needs `pkg-config` plus the OpenSSL and D-Bus development packages.

With Nix:

```sh
nix run github:XMadFoX/madcommit -- --help
nix profile install github:XMadFoX/madcommit
```

## Quickstart

```sh
madcommit auth login      # once per endpoint; stores the key in the OS keyring
git add -p
madcommit -o plain        # print the message only
madcommit                 # edit the message in git's editor, then commit
```

> [!WARNING]
> Every run sends the following to the configured endpoint, including runs with `-o plain`:
>
> - the staged diff (unstaged and untracked files are left out, binary files are replaced with a placeholder)
> - the full messages of up to 10 recent non-merge commits
> - the prompt template
> - the `-m` text, if given
>
> Check staged changes and recent history for secrets before you run it against a third-party API.

## Usage

Run `madcommit --help` for all options and subcommands.

Use `-m` to tell the model why you made the change. Unlike `git commit -m`, madcommit does not use this text as the commit message:

```sh
madcommit -m "the old timeout dropped slow uploads"
```

By default madcommit runs `git commit --edit` with the draft as the starting message, so the commit behaves like any other `git commit`: git picks the editor (`GIT_EDITOR`, `core.editor`, `VISUAL`, `EDITOR`), runs your hooks, cleans up the message (`commit.cleanup`), and signs the commit when `commit.gpgsign` is true. It aborts when the editor exits with an error, for example `:cq` in Vim, when the message is empty, or when a hook (`pre-commit`, `prepare-commit-msg`, `commit-msg`) rejects the commit. After a failure, `COMMIT_EDITMSG` holds the draft if `pre-commit` failed, otherwise the last text that git or your editor wrote there. Retry with `git commit -e -F "$(git rev-parse --git-path COMMIT_EDITMSG)"`.

To use another provider, pass its endpoint and model. Each endpoint has its own stored key:

```sh
madcommit --endpoint https://openrouter.ai/api/v1/ auth login
madcommit --endpoint https://openrouter.ai/api/v1/ --model openai/gpt-4.1-mini
```

Put the endpoint and model in `config.toml` to make them the default.

## Configuration

On the first run, madcommit writes `config.toml` with its default settings. On Linux it lives at `~/.config/madcommit/config.toml`. macOS and Windows use their platform config directory. Command-line flags override the file.

### Templates

madcommit picks the prompt in this order:

1. `--template <path>`, resolved from the current directory.
2. `template_path` in `config.toml`, resolved from the directory containing `config.toml`.
3. `madcommit-template.md` at the Git repository root. madcommit finds it from any subdirectory.
4. The built-in prompt, [`template.md`](template.md).

A path given through `--template` or `template_path` that does not exist is an error. To write your own template, start from a copy of [`template.md`](template.md) saved as `madcommit-template.md` in your repository.

> [!NOTE]
> madcommit no longer discovers a file named `template.md` in the repository. If your `config.toml` points `template_path` at `template.md` or at a path inside an installed package, delete that line to go back to the built-in prompt.

## Authentication

madcommit stores one key per normalized endpoint in the OS credential store. That is Secret Service on Linux, Keychain on macOS, and Credential Manager on Windows. Keys never go into `config.toml` or the repository. `auth` works outside a Git repository.

`auth login` asks for the key with hidden input, calls `{endpoint}models` with it, and saves it only after a successful response. It does not follow redirects. A stored key is only sent to the endpoint it was saved for.

If the API rejects a stored key during a run, madcommit asks before replacing it and retries once. Rate limits, network failures, and permission errors leave the key and store alone.

### `OPENAI_API_KEY`

When `OPENAI_API_KEY` is set, madcommit uses it and ignores stored keys. If the API rejects it, change or unset the variable. `auth login` still saves a key, but the variable keeps precedence. Scripts and CI should use the variable.

> [!WARNING]
> The variable is used for whatever endpoint is selected. With `--endpoint` pointing at another provider, an OpenAI key in `OPENAI_API_KEY` goes to that provider. Unset it before you switch.

### Linux keyring

Secret Service needs a running provider such as GNOME Keyring, KWallet, or KeePassXC, and a D-Bus session. On a minimal system or NixOS without one, the keyring cannot be opened. You can then set `OPENAI_API_KEY` or opt into the plaintext credential file below.

<details>
<summary>Plaintext credential file fallback</summary>

> [!WARNING]
> This file is not encrypted. Anyone who can read it can use the key.

If the keyring cannot be opened on an interactive run with no key, madcommit asks whether to store the key in a plaintext file instead. The question shows the file path, and the default answer is no. Noninteractive runs never ask and never create the file.

madcommit remembers the answer for that endpoint and does not ask again. If you chose the keyring and it later cannot be opened, madcommit does not switch to the file by itself. Run `madcommit auth login` to opt in. It asks again, and the default is still no.

On Linux the file is `~/.local/share/madcommit/credentials.json`. `auth status` prints the exact path on every platform. The directory must be mode `0700` and the file `0600`, both owned by you. madcommit refuses symlinks, hard links, other owners, extra permission bits, and malformed files. Its errors never include the file contents. Keep the file out of Git repositories and out of `config.toml`.

On platforms where madcommit does not implement these owner and mode checks, it does not offer the file. Use the keyring or `OPENAI_API_KEY` there.

</details>

<details>
<summary>Logging out</summary>

`auth logout` deletes the endpoint's key from both the keyring and the credential file, then clears the saved store choice. If the keyring cannot be opened, logout stops and keeps the choice. That way a key left in the keyring cannot become active on the next run. Start the keyring service and run logout again.

To stop using the credential file, run `auth logout` while the keyring is available. Deleting the file by hand also deletes the saved choice, and any key still in the keyring becomes the default again.

</details>

## Logging

Each run appends to `madcommit_rCURRENT.log` in the platform state directory. On Linux that is `~/.local/state/madcommit/logs/`. Other platforms use the local data directory. The log rotates daily or at 5 MB, whichever comes first, and keeps the 7 newest rotated files.

`RUST_LOG` sets the level, for example `RUST_LOG=debug` or `RUST_LOG=madcommit=trace`. When it is unset, the file gets madcommit's info messages and warnings from dependencies, and stderr only shows errors. When it is set, the same messages also go to stderr. At `debug` and above, the log contains the full messages of the recent commits sent to the model.

## Development

```sh
nix develop      # toolchain, OpenSSL, D-Bus
cargo test
cargo clippy
```

`scripts/seed-e2e-repo.sh [DIR]` creates a throwaway repository for manual end-to-end runs. Without `DIR` it uses `mktemp -d /tmp/madcommit-e2e.XXXXXX`. The repository has Conventional Commits history, a merge commit, and a staged change that modifies, adds, deletes, and renames files and adds a binary file. It also has unstaged and untracked changes that must not reach the prompt. Run madcommit from the root or a subdirectory. Set `XDG_CONFIG_HOME` to a temporary directory to keep your real config untouched. For offline runs, point `--endpoint` at a local stub such as `http://127.0.0.1:PORT/v1`.

## License

[MIT](LICENSE)
