# Deploys

A deploy brings one service to its current definition and, for built services, to a commit.
It is a plan like everything else:

```
marik service deploy shop/dev/api [--ref main|v1.4.0|<sha>] [--rebuild]
marik plan apply <plan-id>
```

Deploys are per service today. Deploying a whole project in one plan (sync / full redeploy)
is planned (#45, slice S4 of the [design note](notes/design-compose-triggers-change-detection.md)).

## What a deploy plan decides

For a **built service** the plan first:

1. fetches the project mirror and resolves `--ref` (default: the project's ref) to a commit,
   which is pinned in the plan, so apply builds exactly what the plan shows;
2. computes the input hash of the service at that commit ([below](#change-detection));
3. picks one of: **build** a new image, **reuse** an existing image with the same hash, or
   "**unchanged since `<sha>`**" when the running image already has that hash.

Then, for every service, it renders the units for the image it would run and compares them
with the installed files:

| Units | Service state | Plan |
|---|---|---|
| changed | any | write the changed units, start or restart |
| identical | stopped | start |
| identical | unhealthy or still settling | restart |
| identical | running and healthy | **up to date, nothing to do**: nothing is written or restarted, no deployment is recorded |
| any | `--rebuild` given | build and restart |

To restart a service that is up to date, use `marik service restart`. A no-op plan re-checks
the host when applied and fails with "make a new plan" if the service changed state meanwhile.
A deploy whose image cannot be planned (no repository, a missing Dockerfile, an input pattern
that matches nothing) carries the finding and no steps.

## How a deploy settles

Apply clears a failed unit, starts or restarts it and then judges the result by the state
systemd settles in, bounded by the health check timing:

- **With a health check** (`Notify=healthy`) the unit is active only once the check passes;
  two active readings are enough.
- **Without one** the unit must stay active for 10 s with no automatic restart (systemd
  `NRestarts`).
- Down for 5 s, or three automatic restarts during the wait, fails the deployment; the error
  says why and how long it waited.

A successful deploy records a deployment row (commit, input hash, image, whether the image was
reused) and, the first time, adds `[Install] WantedBy=default.target` so the service comes
back after a reboot. Services that were defined but never deployed do not start at boot.

## Change detection

Built services rebuild only when something they are built from changed.

- **Project mirror.** One bare partial clone per project in the workspace home,
  `~/.cache/maurice/git/<project>.git` (`--filter=blob:none`; a full clone when the server
  ignores filters). Builds export the pinned commit from it with `git archive`.
- **Inputs.** `buildInputs` (or repeated `--input`) are globs from the repository root: `*` and
  `?` within a path segment, `**` for any depth, a plain path names a file or a whole
  directory. Without inputs the whole build context counts. Every pattern must match a file at
  the deployed commit, otherwise the plan has an error finding.
- **Input hash.** SHA-256 over the git object ids of the matched files, the Dockerfile, the
  `.containerignore`/`.dockerignore` of the context, the resolved build args and the target.
  Base images are not part of it.
- **Tags.** The image is `localhost/<workspace>/<project>/<service>:in-<first 16 hex>`. If
  that tag exists, the deploy reuses it: reverting to an earlier commit, deploying the same
  inputs in another environment, or two branches with the same files build once.
- **Build args.** `${SOURCE_COMMIT}` is the newest commit that touched the inputs, so it stays
  stable while they do; `${MAURICE_GIT_SHA}` is the deployed commit and makes every commit a
  rebuild.

Example: a monorepo service that needs its own folder, a shared package and the lockfile.

```
marik service upsert shop -f api.json --env dev --project app \
  --input 'services/api/**' --input 'packages/db/**' --input package.json --input pnpm-lock.yaml
```

With explicit inputs an image reused for a later commit contains the older copies of files
outside the inputs (a README, another app's sources). Leave inputs empty when the image really
depends on everything in the context.

## Forcing a rebuild

`--rebuild` builds even if an image for the same inputs exists, with `--no-cache --pull=always`
(fresh base images, no layer cache), and restarts the service. The web UI has a rebuild
checkbox in the deploy dialog.

## Container names and versions

A container is named `<env>-<service>-<image version>`: the image tag, `in-<hash>` for built
images. The name changes when the image changes, not with every commit. The workspace edge
reads the container name from the installed unit, so routes follow a new name on the next
deploy. Images built before change detection keep their commit-based tags until rebuilt.

## Rollback

There is no rollback command yet. The previous `MAURICE_IMAGE_KEEP` images of each built
service (default 2) stay in the workspace user's store, so deploying an earlier commit with
`--ref <sha>` reuses its image without building. Blue-green deploys with an instant switch back
are planned (#24).

## Clean-up after a deploy

After a successful deploy of a built service, images of that service that no deployment keeps
are untagged (per service of the workspace: the current image, the previous `MAURICE_IMAGE_KEEP`
and anything an installed unit names), then `podman image prune` removes dangling images. It
runs without `--all` and `--build-cache`, so base images and the layer cache stay. Failures are
logged and never fail the deploy.

## What is not there yet

| | Issue |
|---|---|
| deploy a whole project (sync / full) in one plan | #45 |
| deploy on git push (webhooks), trigger rules, a deploy page | #26, #40, #48 |
| registry, deploy by digest, cache across hosts | #25 |
| blue-green and canary | #24, #36 |
| promote a deployment between environments | #37 |
| suggested inputs from pnpm / cargo / go workspaces, base image digests in the hash | #49 |
| compose import and compose files linked to a project | #46, #47 |
