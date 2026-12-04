# Multi-tenancy

One FerrisRBE deployment can serve organizations that must not see each
other's work. A tenant is a group of the OIDC issuer ([oidc.md](oidc.md));
every gRPC call and HTTP request acts for one tenant of its caller, and an
operator role sees them all. Off by default: without `FERRIS_TENANT_GROUP_PREFIX`
or `FERRIS_TENANT_GROUPS` every call acts for one shared namespace, as before
tenants existed.

## What is kept apart

| Data                                  | Per tenant | How                                                                                         |
| ------------------------------------- | ---------- | ------------------------------------------------------------------------------------------- |
| Action Cache (L1, disk, S3)           | yes        | keyed by `sha256(tenant, action digest)`; the shared namespace keeps the plain digest       |
| Operations in flight, `WaitExecution` | yes        | identical actions merge only within a tenant; another tenant's operation is `NOT_FOUND`     |
| Remote Asset fetches with credentials | yes        | a `FetchBlob` sending `http_header` qualifiers is cached for the tenant, which later reads it with or without them (the shared namespace likewise, when tenancy is off); public ones shared |
| Builds (BES), their logs and profiles | yes        | the tenant is recorded when the stream starts; other tenants get `404`                      |
| Target and test indexes and histories | yes        | one aggregate per tenant and label                                                          |
| Workers, externals cache              | platform   | operators only                                                                              |
| Metrics                               | platform   | `rbe_metrics`/`rbe_prometheus` operators only; `/metrics` itself is unauthenticated         |
| Workers bound to a tenant             | yes        | a worker whose token is `<tenant>:<token>` runs that tenant's actions only                  |
| CAS                                   | shared     | addressed by content: a blob is readable by whoever knows its digest                        |

The CAS is shared on purpose, so identical inputs and outputs are stored once.
What a tenant can learn from it is whether a digest exists, through
`FindMissingBlobs`.

## Turning it on

1. **The issuer.** Tenant names are lowercase letters, digits, `-`, `_` and
   `.`, up to 63 characters, starting with a letter or digit. A group becomes
   a tenant by its name, after `FERRIS_TENANT_GROUP_PREFIX`, or one by one in
   `FERRIS_TENANT_GROUPS` (`<group>=<tenant>,...`); other groups are ignored.
   Entries that do not parse are logged at start and skipped; tenancy stays on
   even when none parses, so a typo refuses everyone but the operators.
   Give the platform operators a role, e.g. `ferrisrbe-admin`, in the claim
   `FERRIS_OIDC_ROLES_CLAIM` reads.
   - Keycloak: groups `/tenants/<tenant>`, and a mapper of type Group
     Membership on the users' client with Full group path on, Add to access
     token on and token claim name `groups`; the operators get a realm role.
   - Okta: groups such as `ferris-<tenant>` in the `groups` claim, and
     `FERRIS_TENANT_GROUP_PREFIX=ferris-`.
   - Entra ID: the `groups` claim carries object ids, so name each in
     `FERRIS_TENANT_GROUPS`; the operators get an app role.
2. **Server** (`rbe-cache`), with gRPC and HTTP auth already on
   (`FERRIS_GRPC_AUTH_ENABLED`, `FERRIS_AUTH_ENABLED`):
   - `FERRIS_TENANT_GROUP_PREFIX=/tenants/` (Keycloak), or `FERRIS_TENANT_GROUPS`
   - `FERRIS_TENANT_OPERATOR_ROLE=ferrisrbe-admin`
   - `FERRIS_AUTH_STATIC_TOKENS` entries become `<tenant>:<token>`. A static token
     without a tenant is refused on every call that acts for a tenant (Action
     Cache, Execution, `FetchBlob`, BES) and sees nothing in the API; the CAS,
     shared by content, still serves it. The server logs how many there are at
     startup.
   - `FERRIS_AUTH_WORKER_TOKENS` may name a tenant the same way (see below); a
     worker token without one stays a worker of the platform.
3. **Bazel.** A user of one tenant changes nothing. A user of several chooses
   with `--remote_instance_name=<tenant>` and `--bes_instance_name=<tenant>`;
   without them the calls that act for a tenant are refused with
   `INVALID_ARGUMENT`.

Everything stored before tenancy stays in the shared namespace: operators
still see it, tenant members do not.

## Workers of a tenant

A tenant can bring its own workers, e.g. a Mac for iOS builds or machines
in its own network. Give each a worker token listed as `<tenant>:<token>` in
`FERRIS_AUTH_WORKER_TOKENS`, and set the token alone as `FERRIS_WORKER_TOKEN` on
the worker. The server binds the worker to that tenant from its credential,
not from the labels it declares: it receives that tenant's actions only, so
no other organization's sources ever reach a machine a tenant controls.
Workers of the platform (tokens without a tenant) keep running every
tenant's actions, so a tenant with its own workers still uses the shared
capacity; `Pool` selects among the workers an action may use.

## Sharing the workers

The queue serves the tenant with the fewest actions running first, and
within a tenant the invocation with the fewest (weighted by
`ExecutionPolicy.priority`). A tenant running many builds at once gets one
share of the platform's workers, not one per build; its builds split that
share.

`FERRIS_TENANT_MAX_RUNNING` caps the actions a tenant runs at once:
comma-separated `tenant=n` entries and `*=n` for every other tenant, e.g.
`*=128,acme=32`. A tenant at its cap keeps its actions queued, the others go
first, and it resumes as its actions finish. The shared namespace, the
platform's own builds, has no cap; entries that do not parse are logged and
ignored.

## Usage per tenant

Prometheus metrics labelled `tenant` (`shared` without tenancy), for usage
and billing:

| Metric                                  | What it counts                                                      |
| --------------------------------------- | ------------------------------------------------------------------- |
| `rbe_tenant_executions_total`           | finished executions, by `outcome`: `success`, `nonzero` or `failed` |
| `rbe_tenant_execution_seconds_total`    | worker time spent on the tenant's actions                           |
| `rbe_tenant_action_cache_lookups_total` | `GetActionResult` calls, by `result`: `hit` or `miss`               |
| `rbe_tenant_actions`                    | actions `queued` and `running` now, which shows a tenant at its cap |

## Checking it

`local/tenancy/e2e.sh` runs Keycloak with the realm in
`local/tenancy/realm.json` (tenants `acme` and `globex`; users `alice` of
acme, `bob` of globex, `carol` of both, `olga` the operator), the server with
tenancy on and a worker in podman, then builds as each user and checks the
Action Cache, the instance-name rule, a static token, the BES API, the target
indexes and the MCP tools; last, with only a worker bound to acme, that
acme's actions run on it and globex's wait. It needs a Keycloak distribution: `bazel run
//:keycloak` from the repository root leaves one in `.keycloak/run`, or set
`KEYCLOAK_HOME`.
