# One-click GitHub setup on a managed box

Status: **not approved.** Built while the user had asked for work to continue
without stopping for questions; the choices below need their review.

- [ ] Approved by user

Source: the TODO in `docs/todo-vps-github-setup.md` (PR #123).

## Choices

| Question | Choice | Why |
|---|---|---|
| Sign-in method | Pasted access token | The TODO allows device code or token. A token needs no OAuth app and no streaming of an interactive prompt. |
| Token transport | SSH stdin (new `ssh.exec` `stdin` input) | A command line shows in the box's process list. |
| Install | Pinned tarball into `~/.local/bin` | Same checksum pattern as the runner recipe; no sudo, no apt repository. |
| User | SSH login user only | Per-OS-user setup can follow. |
| Approval | Gate at `login` | That step leaves a credential on the box. |
| Placement | Card on Fleet, in the `utilities` app | Next to the GitHub runner. The TODO's "during VPS setup" prompt is not built. |

## Not built

- Device-code sign-in.
- Offering this from the provision or import flow.
- Removing the sign-in from the UI.
- Choosing an OS user other than the SSH login.
