# Edge, routes, domains and TLS

Nothing a service listens on is reachable from outside its environment network until you
expose it. Exposing goes through two tiers of Caddy (ADR-009):

- **Host edge**: `maurice-edge.service`, a rootful Caddy installed by `host prepare`, on ports
  80 and 443 with `Network=host`. It terminates TLS and maps each domain to
  `127.0.0.1:<block port>`. Config: `/etc/maurice/edge/host.json`.
- **Workspace edge**: one rootless Caddy container per workspace (`edge.container`, container
  `edge`), created when the workspace's first route is exposed. It joins every environment
  network, publishes the workspace's port block and proxies each block port to a container by
  name. Config: `~/edge/edge.json` in the workspace home.

Both are driven by writing their config file and running `caddy reload` over a Unix admin
socket inside the container (`podman exec`), so no Caddy admin API is reachable over the
network. The panel rebuilds both configs from its tables.

## Routes

```
marik route expose shop/prod/web --port 80                         # public route, next free block port
marik route expose shop/prod/web --port 80 --domain shop.example.com [--tls auto|internal|off] [--public-ip 203.0.113.10]
marik route expose shop/prod/api --port 8080 --internal            # reachable from other workspaces only
marik plan apply <plan-id>
marik route list shop
marik route status shop                                            # both edges' state
maurice route unexpose <route-id> && maurice plan apply <id> --confirm
```

A route maps one container port of a service to a port of the workspace block (`--block-port`,
default the next free one). Visibility:

| | Listens on | Reached by |
|---|---|---|
| public (default) | `127.0.0.1:<block port>` | the host edge for its domains; you, through an SSH tunnel |
| `--internal` | `10.200.0.1:<block port>` (`MAURICE_INTERNAL_ADDR`) | containers of other workspaces |

Rootless containers cannot reach the host's loopback, which is why internal routes bind to a
dedicated address on the dummy interface `maurice0`. Named cross-workspace links
(`{{shop.web.url}}`) are not built yet (#30); today a consumer uses the address and port.

Ports a service publishes directly are carved out of the workspace edge's ranges; the edge
unit is rewritten and restarted when that set changes, otherwise routes only reload.

## Domains and TLS

```
marik route add-domain <route-id> www.shop.example.com [--tls auto] [--public-ip 203.0.113.10]
marik route remove-domain <domain-id>
```

| `--tls` | Meaning |
|---|---|
| `auto` (default) | certificate from a public CA through ACME (HTTP-01). The domain must resolve to the host and port 80 must be reachable. Set `MAURICE_ACME_EMAIL` for the account contact. |
| `internal` | certificate from Caddy's own CA; browsers will not trust it |
| `off` | plain HTTP on port 80 |

`--public-ip` binds the domain to one address of the host instead of all of them. Unknown
hosts get a 404 from the host edge. Routes and domains are addressed by id: `route list` prints
route ids, but no CLI command prints domain ids yet, so remove a domain from the service page's
Expose card in the web UI.

## Status

| | |
|---|---|
| Public routes with domains, `--tls off` | ran a real project on the dev VM (a wildcard DNS name pointing at the VM) |
| `--tls auto` on a real public domain, renewal | implemented, **not verified** on a host (#57) |
| `--tls internal`, `--internal` routes | verified on the dev VM (internal CA; a route reached from a container in another workspace) |
| `--public-ip` | implemented, not verified on a host |
| DNS-01 and wildcard certificates | planned |
| Blue-green and canary weights on routes (ADR-010) | planned (#24, #36) |

## Things to know

- Routes point at container names, and a container's name changes with its image version
  ([deploys](deploys.md#container-names-and-versions)). The edge reads the name from the
  installed unit, so routes follow on the next deploy. A known issue (#56): when a
  deploy renames a container, the route can fail once until the edge is reloaded with the new
  name.
- The panel itself is not exposed through the edge. Reach it over SSH.
