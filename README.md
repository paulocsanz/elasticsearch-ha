# elasticsearch-ha

Elastic's `docker.elastic.co/elasticsearch/elasticsearch` image, unmodified, with a small Rust wrapper in front of
it, following the contract the `clickhouse-ha`, `mongo-ha`, `redis-ha` and `mysql-ha` images share. It runs a
single node, a node of a cluster, or the proxy in front of one (see [Cluster](#cluster)).

The Elasticsearch in the image is Elastic's own distribution, under the Elastic License 2.0 it ships with; this
repository adds only the wrapper. Nothing above Elastic's free Basic tier is turned on, and the wrapper never
touches licence keys.

## What the wrapper changes

| | Upstream image | This image |
|---|---|---|
| No password given | Starts, and `elastic` has no password until one is set with a tool inside the container | Refuses to start |
| Password after the first start | `ELASTIC_PASSWORD` is a bootstrap password: ignored once a password is stored through the API | `ELASTIC_PASSWORD` is the password of `elastic` at every start; a different stored one is replaced |
| Heap | Half of the memory the container may use, every page touched at start: 1.98 GiB held by an empty node under a 3 GB limit, about 16 GB under a 32 GB one | 1 GB unless `ELASTICSEARCH_HEAP` says otherwise: 1.45 GiB held by an empty node |
| TLS and certificates | Generated into the container on first start, HTTPS with a CA nobody outside has, gone with the container | Plain HTTP on 9200; TLS is left to the platform in front |
| Volume owned by root | The server stops with a fatal error while booting | The data directory is handed to the server's user (1000) |
| Log | One JSON object per line with the level under `log.level`; JVM warnings as plain text on stderr | One JSON object per line with `level` and `message`, whatever the source |
| Health | none | `GET :8080/health` and `GET :8080/role` |
| Server stops on its own | Container exits with the server's code | Container always exits with a failure |

The server is started through upstream's own entrypoint, as upstream's user, under `tini`. A setting given as an
environment variable (`cluster.name=mine`) or on the command line (`-E cluster.name=mine`) reaches it as it would
upstream, except the six the wrapper decides:

| Setting | Value | Why |
|---|---|---|
| `discovery.type` | `single-node` | One node that elects itself |
| `xpack.security.enabled` | `true` | The health probe and the password depend on it |
| `xpack.security.autoconfiguration.enabled`, `xpack.security.enrollment.enabled` | `false` | No certificates or enrolment tokens generated into the container |
| `xpack.security.http.ssl.enabled`, `xpack.security.transport.ssl.enabled` | `false` | Plain HTTP on 9200 for the platform's proxy |

A different value for one of them is replaced, with a warning in the log.

Running another program (`docker run <image> bash`, `elasticsearch-keystore list`) bypasses the wrapper and runs as
upstream's user.

## Variables

| Variable | Default | |
|---|---|---|
| `ELASTIC_PASSWORD` | required | At least 6 characters. Or `ELASTIC_PASSWORD_FILE` |
| `ELASTICSEARCH_HEAP` | `1g` | A JVM size (`512m`, `4g`), or `auto` for upstream's own sizing. A `-Xmx` in `ES_JAVA_OPTS` wins over it |
| `ES_JAVA_OPTS` | none | Upstream's; kept next to the heap |
| `ELASTICSEARCH_SHUTDOWN_TIMEOUT` | `60` | Seconds the server gets after SIGTERM before it is killed |
| `HEALTH_PORT` | `8080` | |

## Password

The wrapper adds a user of its own (`railway-wrapper`) to the file realm before the server starts, with a password
made for that start and kept in memory. The file realm lives in the container, not on the volume. With it the
wrapper asks for the cluster's health and, once the node answers and has loaded its security index, checks that
`ELASTIC_PASSWORD` gets in as `elastic`; when it does not, it stores it. `/health` is 503 until then.

The wrapper waits for the security index because of what the server does without it. For about a second after a
restart the index looks absent, and the server checks `elastic` against the bootstrap password, which is the
variable's value: asked then, it lets the variable's value in whatever is stored, and refuses it a second later.

On a first start there is no such index. The server creates it on its own a few seconds in and answers `elastic`
with a 503 while it does, so the wrapper does not wait for that: finding no index, it stores the password, which
creates it. When the server got there first, the variable's value already gets in, as the bootstrap password, and
nothing is stored. Either way the index is there and loaded before `/health` says 200.

So changing the password is changing the variable and redeploying. A password set through the API or Kibana lasts
until the next start.

## Health

`/health` is 200 once the node answers for its cluster and the password is in effect, with the cluster's colour in
the body (`{"status":"ok","cluster":"yellow"}`). It does not wait for green or yellow: a platform stops a
deployment whose health check does not pass in time, and recovering the shards of a large volume takes as long as
the volume is large. A read of an index whose shard has not started yet is a 503 from the server; a client that
needs its indices waits for the colour to leave `red`.

`/role` is 200 `{"role":"primary"}` when healthy. In a cluster it says something else: see below.

## Cluster

A node that has run on its own becomes the first node of a cluster by being restarted with
`ELASTICSEARCH_CLUSTER_ENABLED=true`; two more containers of the same image, on empty volumes, join it. Every node
is master-eligible and holds data. A third container in `ELASTICSEARCH_MODE=edge` is HAProxy: plain TCP on 9200,
round-robin over the nodes whose `/health` is 200, and its counters on `:8404/stats`.

| Variable | On | |
|---|---|---|
| `ELASTICSEARCH_CLUSTER_ENABLED` | every node | `true` |
| `ELASTICSEARCH_SEED_HOSTS` | every node | The other nodes' private hostnames, comma-separated |
| `ELASTICSEARCH_CA_HOST` | every node but the first | The first node's private hostname. Unset is what makes a node the first |
| `ELASTICSEARCH_NODE_NAME` | | Default: the first label of `RAILWAY_PRIVATE_DOMAIN`, which is also the address published to the other nodes |
| `ELASTICSEARCH_CERT_DAYS` | | Default `820` |
| `ELASTICSEARCH_MODE` | the proxy | `edge` |
| `ELASTICSEARCH_NODES` | the proxy | The nodes' private hostnames, comma-separated |
| `HEALTH_CHECK_PORT`, `HAPROXY_MAX_CONN`, `HAPROXY_TIMEOUT_CONNECT`, `HAPROXY_TIMEOUT_CLIENT`, `HAPROXY_TIMEOUT_SERVER`, `HAPROXY_TIMEOUT_CHECK`, `HAPROXY_CHECK_INTERVAL` | the proxy | |

In a cluster the wrapper decides these instead of `discovery.type`:

| Setting | Value | Why |
|---|---|---|
| `discovery.seed_hosts`, `node.name`, `network.publish_host` | from the variables above | |
| `xpack.security.transport.ssl.*` | on, `verification_mode: certificate`, the files below | Elasticsearch refuses to form a cluster of more than one node with security on and the transport in the clear |
| `node.attr.railway_root` and `cluster.routing.allocation.awareness.attributes=railway_root` | `true` on the first node, `false` on the others | One copy of every shard that has a replica stays on the first node |
| `cluster.routing.rebalance.enable` | `replicas` | A primary with no replica is not moved off the node it is on |

`discovery.type` and `cluster.initial_master_nodes` are not passed on. The wrapper never names initial master
nodes: a first node that lost its volume would start a second cluster next to the one the others still form. So
a first node on an empty volume waits and says so in the log.

**Certificates.** The first node makes a CA on its volume (`railway-wrapper/tls`, root's, which the server's user
cannot enter) and signs its own certificate. Every other node makes its own key and asks the first node to sign it:
`POST :8080/tls/sign`, with a bearer token derived from `ELASTIC_PASSWORD`, so no extra secret is shared. It asks
until it is signed; later starts use what is on the volume and ask again only within 30 days of the end or when the
hostname changed. HTTP on 9200 stays plain.

**`/role`.** 503 on every node but the first. On the first node it is 200 while that node holds a started copy of
every shard, and 503 with the names of the indices it does not hold otherwise (an index created with no replica
can land on another node). That is the question the way back depends on.

**Back to one node.** Delete the other nodes and their volumes and start the first without
`ELASTICSEARCH_CLUSTER_ENABLED`. The wrapper finds its own note on the volume that the node was in a cluster and
runs `elasticsearch-node unsafe-bootstrap` once before the server, which makes the node the whole cluster again.
Every index with a copy on it is there; an index whose only copies were on the deleted volumes is gone, which is
what `/role` warns of beforehand.

Limits:

- The CA key is on the first node's volume only. If that volume is lost the other two keep serving, and nothing
  in the wrapper brings a third node back.
- Two nodes down out of three stops the cluster: no master without two of the three.
- A certificate is renewed at a start, not while running.

## Tests

```bash
cargo test -p elasticsearch-wrapper
test/e2e.sh                      # one node: builds the image, then runs every scenario
test/e2e-ha.sh                   # a cluster: one node becomes three behind the proxy, and one again
IMAGE=<tag> test/e2e.sh          # against an image that is already built
```

Both start their nodes with a 512 MB heap and turn the disk watermark check off for their own containers (a node
above its high watermark assigns no shard, and a test host's disk is often nearly full). The cluster one runs up
to four nodes at once.

## Template

`template/elasticsearch.json` is the Railway template record: one service on this image with a volume at
`/usr/share/elasticsearch/data`. No public networking is declared; a public domain on port 9200 gives HTTPS.

`template/elasticsearch-ha.json`, written by `template/build-ha.py`, is the overlay applied on top of that
service: it becomes `Elasticsearch-1`, the first node, `Elasticsearch-2` and `Elasticsearch-3` join it, and
`Elasticsearch HA` is the proxy clients connect to. The single-node record names the overlay in `haTemplateCode`.
