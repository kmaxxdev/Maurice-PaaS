# Auth, roles, tokens and audit

Every panel call needs a signed-in user (ADR-011): a browser session or a bearer token.

## Users and roles

| Role | May |
|---|---|
| `viewer` | read everything it can see |
| `operator` | plan everywhere; apply in `dev` |
| `admin` | everything, including users, tokens, backup targets and environments |

Apply in `staging` and `prod` needs an **administrator behind a human credential**: a browser
session, a token from `marik login`, or a token created with "human" on. Bot tokens (human
off) can never apply there, whatever their owner's role.

`host prepare` creates the first administrator `admin` and prints its password once.
Administrators create, disable and change the role of users in the web UI (Settings → Users);
passwords have at least 12 characters and are stored as argon2id hashes. A user cannot yet
change their own password from the UI or CLI; `sudo maurice host password-reset <login>`
prints a new random one and ends that user's sessions.

## Sessions and tokens

- **Browser sessions** live in an HttpOnly, SameSite cookie with a 12-hour idle expiry.
- **`marik login`** asks for the password (or reads `MAURICE_PASSWORD`) and stores a token named
  `cli@<host>` in `~/.config/maurice/token`. `MAURICE_TOKEN` overrides the file.
  `marik logout` forgets it, `marik whoami` shows its owner.
- **API tokens** are created by their owner in Settings → API tokens: a name, a scope
  (`read`, `plan` or `apply`; each includes the ones before), an optional list of workspaces,
  human or not, and an optional expiry in days. The secret is shown once. A token never does
  more than its owner's role allows. Tokens are listed with their last use and can be revoked.

Clients send `Authorization: Bearer <token>`:

```
curl -s -X POST http://127.0.0.1:7700/maurice.v1.Workspaces/List \
  -H "authorization: Bearer $MAURICE_TOKEN" -H 'content-type: application/json' -d '{}'
```

## CLI tiers

One binary, three names (ADR-007). The name it is invoked by is the tier:

| Name | Use it for | Destructive plans |
|---|---|---|
| `marik` | everyday work: read, plan, deploy, restart, stop, exec, backups | refused, with a hint to use `maurice` |
| `maurice` | everything | applied only with `--confirm` |
| `maurice-odysseus-stella` | scripted recovery | applied without `--confirm`, but only with `--yes-i-mean-it` or `MAURICE_FORCE=1` |

Some commands need the `maurice` tier regardless of the plan: `secret delete`, `serve`,
`host user-delete` and `host password-reset`. `marik tier` prints the tier in effect. Tiers
are a guard against accidents in the CLI, not a permission: what a caller may do is decided by
the panel from the user's role and the token's scope.

Destructive means a plan deletes data or users or cannot be undone from the panel: deleting a
workspace or a service, purging volumes, an in-place restore.

The CLI sends its tier in the `Maurice-Tier` header, so the audit log shows how a change was
made.

## Audit log

Every state change writes a row: time, principal (user, token, or `timer:<unix user>` for
scheduled backups), action, target, tier, outcome and detail. `service exec` records the
command with values that look like credentials masked. Operators and administrators read the
log in Settings → Audit log or through `Auth.ListAudit`.

## Not built yet

OIDC and TOTP logins, a password change screen (#58), user and token commands in the CLI.
