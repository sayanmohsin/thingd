# Security

thingd's security model and hardening options.

## Persistent storage encryption

Native persistent storage can use authenticated encryption with a 32-byte key
represented as 64 hexadecimal characters at the CLI, SDK, and sidecar
boundaries. This applies to the default RocksDB backend and the experimental
ThingDB backend. The key is required to open an encrypted database; the runtime
fails closed on missing, invalid, or wrong keys and never falls back to memory.

See [Storage backends](./storage-backends.md) for backend selection and safe
logical repack procedures.

Storage encryption is independent of `THINGD_AUTH_TOKEN`: authentication
protects network access, while the encryption key unlocks local database
files. MCP clients do not receive or transmit the storage key.

Keep keys in a deployment secret manager or protected environment injection.
Do not commit them, place them in Docker image layers, include them in MCP
configuration, or print them in diagnostics. Losing the key makes the encrypted
data unrecoverable by design. Changing the environment variable does not rotate
the key; use offline re-encryption to create a new destination.

Filesystem backups remain encrypted and require the same key. JSON snapshots
and logical exports are decrypted plaintext artifacts and need separate access
controls.
Supplying an encryption key for a non-empty directory without an encryption
manifest fails; use offline re-encryption to migrate existing plaintext data.

## Authentication

thingd uses Bearer token authentication via the `Authorization` header.

Hosted thingd Cloud app backends additionally use a project publishable key via
`X-Thingd-Publishable-Key`. Publishable keys are intended for browser and
mobile bundles; never embed a Cloud secret API key or engine runtime token in
an app. Project-user access tokens are scoped to one Cloud project and should
be stored with the platform's secure storage facilities.

The credentials have separate responsibilities:

| Credential | Boundary | Safe for a public app bundle? |
|---|---|---|
| Cloud operator CLI token | `thingd cloud` administration | No |
| Project secret API key | trusted automation | No |
| Project publishable key | hosted app-client discovery and requests | Yes |
| Project-user access token | one signed-in app user | No; store securely |
| Thingd runtime token | direct engine or sidecar access | No |

The [Nice Rep mobile setup](./nice-rep.md) shows how the CLI returns the
publishable key without placing the operator token in an Expo bundle.

**Configuring a token:**

```yaml
# config.yaml
auth:
  token: "replace-with-a-strong-random-token"
  allow_unauthenticated: false
```

Or via environment variable:

```bash
export THINGD_AUTH_TOKEN="$(openssl rand -hex 32)"
```

Static documentation and GitHub Pages are public and never receive runtime
tokens, Cloud project API keys, or encryption keys. The examples in this
repository use placeholders; create and inject real credentials through the
deployment environment or the Cloud dashboard.

**Token requirements:**
- Minimum 16 characters when `allow_unauthenticated` is `false`
- Single-tenant startup requires a token of at least 16 characters unless
  `allow_unauthenticated` is explicitly enabled.
- Production mode rejects `allow_unauthenticated: true` and requires a bearer token for single-tenant deployments

**Unauthenticated endpoints:**
- `/healthz` — public liveness endpoint (always unauthenticated)
- `/ready`, `/metrics` — public in single-tenant mode; in `multi-tenant` mode these require authentication so tenant databases cannot be enumerated or instantiated without credentials
- Cluster topology endpoints require authentication.

**Multi-tenant mode:**

Multi-tenant mode supports either static per-tenant bearer tokens or
`tenant-jwt` authentication. For hosted gateways, `tenant-jwt` is preferred:
the engine validates a signed tenant claim from the configured JWKS endpoint,
using the explicitly selected `jsonwebtoken` AWS-LC-RS crypto backend at build time,
and a caller-supplied tenant header is never trusted by itself.

```yaml
tenant:
  mode: multi-tenant
auth:
  mode: tenant-jwt
  jwks_url: "https://cloud.example/.well-known/jwks.json"
  issuer: "https://cloud.example"
  audience: "thingd-runtime"
  tenant_claim: tenant_id
```

Static self-hosted configuration remains available:

```yaml
tenant:
  mode: multi-tenant
auth:
  mode: bearer
  tenant_tokens:
    tenant-a: "tenant-a-token-min-16-chars"
    tenant-b: "tenant-b-token-min-16-chars"
```

## Dashboard access

`thingd dashboard` serves its browser UI on loopback on the user's computer.
The local CLI and dashboard can connect to a remote Thingd database using its
URL and credentials. To inspect the same remote database from another device,
run the CLI and dashboard on that device with valid database credentials.

The dashboard validates the local Host and browser Origin against its actual
listening port. Foreign websites and unsupported Host values are rejected for
reads and writes, and wildcard CORS is disabled. Same-origin requests on custom
local ports and non-browser requests without Origin remain supported.

Each dashboard launch generates a separate access credential for its API routes.
The CLI opens the browser with the credential in the URL fragment, which the
dashboard removes after storing it for the browser session. Destination database
credentials can change without changing dashboard access. An unsuccessful
replacement open leaves the existing database usable. Keep the launch URL private.

## TLS / HTTPS

Clients require HTTPS when sending credentials to remote endpoints. HTTP is
supported for loopback development. Authenticated requests reject redirects.
Tenant JWKS and LLM credentials follow the same transport requirements.

Clearing the default database requires the separate `auth.admin_token`
credential, supplied through `THINGD_ADMIN_TOKEN` or configuration and sent in
the `X-Thingd-Admin-Token` header alongside ordinary API authentication.
The operation is unavailable when the admin token is unset.

thingd-server does not serve HTTPS directly. The recommended deployment pattern uses a reverse proxy:

**Option 1: nginx (recommended)**

```nginx
server {
    listen 443 ssl;
    server_name thingd.example.com;

    ssl_certificate /etc/letsencrypt/live/thingd.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/thingd.example.com/privkey.pem;

    location / {
        proxy_pass http://127.0.0.1:8757;
        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    }
}
```

**Option 2: Caddy**

```caddyfile
thingd.example.com {
    reverse_proxy 127.0.0.1:8757
}
```

## CORS

CORS is configurable via `hardening.cors_allowed_origins`:

```yaml
hardening:
  cors_allowed_origins:
    - "http://localhost:8757"
    - "https://thingd.example.com"
  cors_max_age_secs: 86400
```

- An empty list enables permissive CORS (`*`) outside production mode; production mode rejects it.
- Only specified origins are allowed in the `Access-Control-Allow-Origin` header
- Methods: `GET, POST, PUT, DELETE, OPTIONS`
- Headers: `Authorization, Content-Type, MCP-Protocol-Version`

## Rate Limiting

Per-IP token bucket rate limiting, enabled by default:

```yaml
hardening:
  rate_limit_enabled: true
  rate_limit_requests_per_minute: 60
```

- Returns `429 Too Many Requests` when exceeded
- Bucket refills over 60-second window
- Keyed by client IP (source port is ignored); untrusted `X-Forwarded-For` headers are ignored
- The in-memory bucket table is capped at 10,000 entries and evicts stale/old buckets under address churn

## Connector restrictions

File and Excel connectors are disabled in multi-tenant mode. On Unix, the
sidecar opens files relative to the configured root and stages a bounded copy
with private permissions. Secure file connectors are unavailable on other
platforms.

Connectors are deny-by-default for server-side access:

```yaml
hardening:
  connector_file_root: "/srv/thingd/imports"
  max_connector_file_bytes: 67108864
  connector_allowed_hosts: ["db.internal.example"]
  connector_private_cidrs: ["10.20.30.40/32"]
  connector_ca_file: "/etc/thingd/database-ca.pem"
  connector_require_tls: true
```

File imports must resolve inside the configured root. Remote CSV response bytes
are capped while streaming. Postgres and MySQL imports must target an exact
allowlisted host. The host must resolve only to public addresses or to
explicitly permitted private or loopback ranges in `connector_private_cidrs`.
The list is empty by default. A host wildcard does not authorize private
addresses. Link-local, reserved and transition addresses cannot be permitted.
The sidecar pins the validated address for the connection and verifies the
certificate against the original hostname.

SQL connectors require `sslMode: "require"` on sidecar requests and verify
both the certificate and hostname. Set `connector_ca_file` to a PEM bundle
for a private certificate authority. The setting is optional when the server
certificate chains to a trusted root. The old `connector_require_tls: false`
setting is unsupported and must be removed. Embedded SQL connectors also
verify certificates and hostnames. Embedded callers can supply a private CA
through `SqlConnectionSecurity` and the connector's `with_security` constructor.
Embedded callers retain control of their destination addresses.
Google Sheets URLs and redirects must resolve only to public IP addresses;
the connector pins the resolved addresses for the request and bypasses proxies.

## Error Sanitization

In production mode, internal error details are stripped from API responses:

```yaml
server:
  production_mode: true
```

- Storage errors map to generic `"Internal server error"` messages
- Full error details are still logged server-side
- In development mode (default), all error details are returned to the client
- When `production_mode` is `true`, a single-tenant bearer token is required and `allow_unauthenticated` must be `false`

## Input Validation

- All SQL queries use parameterized bindings (no string interpolation for user values)
- Filter keys for `json_extract` are validated against alphanumeric, underscore, and dot characters only
- LIMIT and OFFSET use bound parameters (not string formatting)
- Payload size is limited via `hardening.max_payload_bytes` (default 512KB)

## CI Security Scanning

The CI pipeline runs the following blocking security checks on pushes to `main`
and pull requests targeting `main`, including release pull requests. Scheduled
scans also run weekly:

- **`cargo audit`** — Rust dependency vulnerability scanning
- **`cargo deny`** — License compliance and duplicate crate detection
- **`pnpm audit`** — Node.js dependency vulnerability scanning
- **CodeQL** — Static application security testing for Rust and JavaScript

## Security Checklist for Production

- [ ] Set `THINGD_AUTH_TOKEN` to a strong, unique token (minimum 16 characters)
- [ ] Deploy behind a reverse proxy with TLS (nginx or Caddy)
- [ ] Configure `hardening.cors_allowed_origins` to your specific origins
- [ ] Enable rate limiting: `hardening.rate_limit_enabled: true`
- [ ] Enable production mode: `server.production_mode: true`
- [ ] Set `hardening.max_payload_bytes` to an appropriate limit for your use case
- [ ] Configure connector roots and host allowlists before enabling imports
- [ ] Require verified TLS with `sslMode: "require"` and configure trusted CA bundles and private destination ranges where needed
- [ ] Configure native storage encryption when filesystem-level protection is insufficient
- [ ] Store `THINGD_ENCRYPTION_KEY` in a deployment secret manager
- [ ] Test encrypted backup restore with the correct key
- [ ] Keep plaintext snapshots and logical exports under separate protection
- [ ] Regularly run `thingd db integrity` to check for corruption
- [ ] Schedule regular backups with `thingd backup --out <path>`

## Vulnerability Reporting

See the [security reporting policy](https://github.com/sayanmohsin/thingd/blob/main/SECURITY.md) for private reporting and
version support. Avoid posting vulnerability details in a public issue.
