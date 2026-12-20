# GitHub setup on a managed box

On a fresh box, `git fetch` of a private repository fails with
`could not read Username for 'https://github.com'`. On **Fleet**, pick the
box and use **GitHub access** to fix that.

1. Create a GitHub access token. Prefer a fine-grained token limited to the
   repositories the box needs. `gh` also accepts classic tokens; see
   `gh auth login --help` for the scopes it expects.
2. Paste it, optionally add a commit name and email, and click
   **Set up GitHub**.
3. Approve the job when it pauses at `login`.
4. **Check status** shows the signed-in account and whether git uses `gh`'s
   credentials.

## What happens on the box

Everything applies to the box's **SSH login user**. Nothing needs root.

| Step | Effect |
|---|---|
| `install_gh` | Skipped if `gh` is found. Otherwise a pinned, checksum-verified `gh` goes to `~/.local/bin`. |
| `login` | `gh auth login --with-token`. Waits for approval. |
| `setup_git` | `gh auth setup-git`, so git over HTTPS uses `gh`'s credentials. |
| `git_identity` | Only with a name and email: sets global `user.name` and `user.email`. |

The box needs Linux (x86_64 or arm64), `git` and `curl`. If a step fails,
fix the cause and retry; each step is safe to repeat, and a new token
replaces the old sign-in. If `~/.local/bin` is not on the user's `PATH`,
git still works, but typing `gh` in a shell may not.

## The token

Remotease keeps the token in memory until the job finishes and sends it to
the box on the command's stdin, so it is not on a command line, in the job
log or in the audit log.

**On the box it is stored.** `gh` saves it in the user's keyring when there
is one, and otherwise in plain text in `~/.config/gh/hosts.yml`, which is
typical on a headless server. Anything running as that user (including agent
CLIs and CI jobs) can use it. Limit the token's repositories and lifetime.

To undo it, press **Sign out of GitHub** on the GitHub card (box page or
Fleet): it runs `gh auth logout --hostname github.com` on the box and stops
git using gh's credentials. Then revoke the token in your GitHub settings —
Remotease cannot do that part for you.

## Capabilities

- `util.github.logout {vps_id}` — signs the box's user out of GitHub; human-only.
- `util.github.setup {vps_id, token, git_name?, git_email?, dry_run?}` — a
  job; destructive, gated at `login`.
- `util.github.status {vps_id}` →
  `{gh_installed, authenticated, account, git_configured}`.
