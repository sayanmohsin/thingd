# Deployment Examples

These examples show the current `thingd` runtime shape.

## Docker Compose

```bash
export THINGD_AUTH_TOKEN="$(openssl rand -hex 32)"
docker compose -f deploy/docker-compose.yml up --build
```

This starts:

- `thingd-leader` on `http://127.0.0.1:8757`
- `thingd-follower` on `http://127.0.0.1:8758`

Both use the exported bearer token. Compose refuses to start if
`THINGD_AUTH_TOKEN` is unset. The host ports are published only on loopback.

Point a Node app at either runtime with:

```bash
THINGD_URL=http://127.0.0.1:8757
THINGD_AUTH_TOKEN=<the-token-exported-before-starting-compose>
```

Then app code can use:

```ts
const db = await ThingD.open();
```

## Kubernetes

Create a bearer-token secret before applying the sidecar manifest:

```bash
kubectl create secret generic thingd-auth \
  --from-literal=THINGD_AUTH_TOKEN="$(openssl rand -hex 32)"
```

```bash
kubectl apply -f deploy/kubernetes/sidecar.yaml
```

The sidecar example places `thingd` next to an app container and exposes it on
`http://127.0.0.1:8757` inside the pod. Both Kubernetes examples use the
`sayanmohsin/thingd:latest` Docker Hub image; pin a release tag or digest for a
deployment that requires reproducible rollouts. The sidecar example uses
`emptyDir`, so its data does not survive removal of the pod.

Create one shared secret before applying the leader/follower manifest:

```bash
kubectl create secret generic thingd-cluster-auth \
  --from-literal=THINGD_AUTH_TOKEN="$(openssl rand -hex 32)"
```

```bash
kubectl apply -f deploy/kubernetes/leader-follower.yaml
```

The leader/follower example shows explicit bridge env vars. Followers forward
MCP traffic to the leader.

## TLS Proxy

`deploy/proxy/Caddyfile` shows the public HTTPS shape:

```txt
agent or ChatGPT
  -> https://thingd.example.com/mcp
  -> Caddy
  -> thingd leader
```

The example forwards `/mcp` and `/healthz` without changing their paths. Set
the domain, contact email, and upstream address for your environment, and keep
`THINGD_AUTH_TOKEN` enabled behind the proxy. The sidecar's `/healthz` route is
public; MCP requests require authentication when configured.
