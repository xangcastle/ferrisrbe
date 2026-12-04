# Sign-in with any OpenID Connect issuer

The server accepts two kinds of bearer credentials: static tokens
(`RBE_AUTH_STATIC_TOKENS`, `RBE_AUTH_READONLY_TOKENS`,
`RBE_AUTH_WORKER_TOKENS`) and RS256 access tokens of one OpenID Connect
issuer. This page covers the issuer. The rest of `crates/server/src/server/auth.rs`
covers who may call what.

## The issuer

`RBE_OIDC_ISSUER` is the issuer exactly as its tokens carry it in `iss`,
trailing `/` included when the issuer has one (Auth0 does). The server reads
`<issuer>/.well-known/openid-configuration` on the first token it validates.
That document must name the same issuer, and its `jwks_uri` gives the
signing keys. A failed discovery is tried again on the next token.

| Provider | `RBE_OIDC_ISSUER`                                  |
| -------- | -------------------------------------------------- |
| Keycloak | `https://<host>/realms/<realm>`                    |
| Okta     | `https://<org>.okta.com/oauth2/default`            |
| Entra ID | `https://login.microsoftonline.com/<tenant>/v2.0`  |

`RBE_KEYCLOAK_URL` and `RBE_KEYCLOAK_REALM` still make the issuer
`<url>/realms/<realm>` for one more release, with a warning in the log.

The UI gets the issuer as `OIDC_ISSUER`, and its client as `OIDC_CLIENT_ID`
(`RBE_OIDC_UI_CLIENT`, default `ferris-rbe-ui`; `RBE_KEYCLOAK_UI_CLIENT` for
one more release), and signs in with `oidc-client-ts`: Authorization Code
with PKCE, the redirect coming back to the site's root (`https://<host>/`),
the session kept in the tab's `sessionStorage` and renewed with its refresh
token. The client has to be public, accept that redirect and, for logging
out, the same URL as a post-logout redirect.

## What a token carries

Each claim name is tried whole first, then as a dotted path, so a namespaced
claim that is a URL still works. The client and user take a comma-separated
list, and the first claim present wins.

| Variable                    | Default              | Okta              | Entra ID                       |
| --------------------------- | -------------------- | ----------------- | ------------------------------ |
| `RBE_OIDC_ROLES_CLAIM`      | `realm_access.roles` | `groups`          | `roles` (app roles)            |
| `RBE_OIDC_GROUPS_CLAIM`     | `groups`             | `groups`          | `groups` (object ids)          |
| `RBE_OIDC_CLIENT_CLAIM`     | `azp`                | `cid`             | `azp,appid`                    |
| `RBE_OIDC_USERNAME_CLAIM`   | `preferred_username` | `email,sub`       | `preferred_username`           |
| `RBE_OIDC_PRINCIPAL_PREFIX` | `keycloak`           | your choice       | your choice                    |

- **Roles** feed `RBE_AUTH_REQUIRED_ROLE`, `RBE_SANDBOX_ROLE` and the tenant
  operator role.
- **Groups** feed `RBE_AUTH_REQUIRED_GROUP` and tenancy
  ([tenancy.md](tenancy.md)).
- **The client** is checked against `RBE_AUTH_ALLOWED_CLIENTS`.
- **The user** names the principal as `<prefix>:<user>`. Audit records and
  sandbox owners keep that name, so changing the prefix changes who owns
  existing sandboxes. A token without a user, a service account's, takes the
  client's name.

A claim that is missing reads as empty. An empty value fails a required role
or group, and never grants one.

## ferris-cli

`ferris-cli login` runs Authorization Code with PKCE against `FERRIS_OIDC_ISSUER`,
with the public client `FERRIS_OIDC_CLIENT_ID`. The endpoints come from the
issuer's discovery document, and the redirect goes to
`http://localhost:<port>/callback`, so the client has to accept a loopback redirect
on any port. It asks for `offline_access`, so a laptop keeps refreshing after
idle hours. ferris-cli was called rbe-cli: for one more release it still
reads each `FERRIS_*` variable under its `RBE_*` name (with a warning),
`RBE_KEYCLOAK_URL`, `RBE_KEYCLOAK_REALM` and `RBE_KEYCLOAK_CLIENT_ID`, and
the files of `~/.rbe` while `~/.ferris` has none.

`~/.ferris/token.json` keeps the issuer and client that the tokens came from, so
refreshing needs no environment. A login made before issuers existed kept a
Keycloak realm instead, and it still refreshes. A login to a realm also writes
the realm, so an older rbe-cli keeps refreshing it.
