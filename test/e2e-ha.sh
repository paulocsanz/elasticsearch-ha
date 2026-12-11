#!/usr/bin/env bash
# End-to-end test of the Elasticsearch wrapper image as a cluster: a single
# node with data becomes three, with the edge in front; nodes die and come
# back; a fourth joins and leaves; the first node goes back to being alone.
#
#   test/e2e-ha.sh                 build the image, then run every scenario
#   IMAGE=<tag> test/e2e-ha.sh     run against an image that is already built
#
# Every container, volume and network carries the label and name prefix below
# and is removed on exit. Nothing else on the Docker host is touched.
set -uo pipefail

cd "$(dirname "$0")/.."

PREFIX="esw-ha-$$"
LABEL="elasticsearch-wrapper-e2e=$$"
NET="$PREFIX-net"
PASSWORD="e2e-password"
FAILURES=0
# Small on purpose: the test host is shared, and four nodes run at once.
HEAP="${HEAP:-512m}"
# The seed list every node is given, itself included, as the template writes it.
ALL="es-1,es-2,es-3"

if [ -z "${IMAGE:-}" ]; then
	IMAGE="elasticsearch-wrapper-e2e:local"
	docker build -q --label "$LABEL" \
		--build-arg "ELASTICSEARCH_VERSION=${ELASTICSEARCH_VERSION:-9.6.0}" \
		-f elasticsearch-wrapper/Dockerfile -t "$IMAGE" . >/dev/null || exit 1
fi

cleanup() {
	docker ps -aq --filter "label=$LABEL" | xargs -r docker rm -f >/dev/null 2>&1 || true
	docker volume ls -q --filter "label=$LABEL" | xargs -r docker volume rm >/dev/null 2>&1 || true
	docker network ls -q --filter "label=$LABEL" | xargs -r docker network rm >/dev/null 2>&1 || true
}
trap cleanup EXIT

pass() { echo "  ok    $1"; }
fail() {
	echo "  FAIL  $1"
	FAILURES=$((FAILURES + 1))
}
check() { # check <description> <command...>
	local description=$1
	shift
	if "$@" >/dev/null 2>&1; then pass "$description"; else fail "$description"; fi
}
is() { # is <description> <actual> <expected>
	if [ "$2" = "$3" ]; then pass "$1"; else fail "$1 (got '$2', want '$3')"; fi
}
json() { # json <python expression over d>: reads JSON on stdin
	python3 -c "import sys,json; d=json.load(sys.stdin); print($1)" 2>/dev/null
}

# A volume the way a platform hands one over: empty but for the filesystem's
# own directory, everything owned by root.
platform_volume() { # platform_volume <name>
	docker volume create --label "$LABEL" "$1" >/dev/null
	docker run --rm --label "$LABEL" -v "$1:/v" --user 0:0 --entrypoint bash "$IMAGE" \
		-c 'chown 0:0 /v && chmod 755 /v && mkdir -p /v/lost+found && chmod 700 /v/lost+found' >/dev/null
}

c() { echo "$PREFIX-$1"; } # container (and volume) name of a node

# node <n> [docker run args...]: one Elasticsearch container, reachable by
# the other containers as es-<n>, on the volume of that name. The disk check
# is off because the test host's disk is nearly full; it reaches the server
# as a setting of the user's, which the wrapper leaves alone.
node() {
	local n=$1
	shift
	docker run -d --label "$LABEL" --name "$(c "$n")" --network "$NET" --network-alias "es-$n" \
		-v "$(c "$n"):/usr/share/elasticsearch/data" \
		-e "ELASTIC_PASSWORD=$PASSWORD" -e "ELASTICSEARCH_HEAP=$HEAP" \
		-e "RAILWAY_PRIVATE_DOMAIN=es-$n" \
		-e cluster.routing.allocation.disk.threshold_enabled=false -e xpack.ml.enabled=false \
		"$@" "$IMAGE" >/dev/null
}
alone() { node "$1"; }
first() { node "$1" -e ELASTICSEARCH_CLUSTER_ENABLED=true -e "ELASTICSEARCH_SEED_HOSTS=$2"; }
member() { # member <n> <seeds>
	node "$1" -e ELASTICSEARCH_CLUSTER_ENABLED=true -e ELASTICSEARCH_CA_HOST=es-1 -e "ELASTICSEARCH_SEED_HOSTS=$2"
}

http_status() { # http_status <n> <url> [curl args...]
	local n=$1 url=$2
	shift 2
	docker exec "$(c "$n")" curl -s -m 10 -o /dev/null -w '%{http_code}' "$@" "$url"
}
wait_healthy() { # wait_healthy <n> [seconds]
	for _ in $(seq 1 "${2:-180}"); do
		[ "$(http_status "$1" http://127.0.0.1:8080/health)" = "200" ] && return 0
		[ "$(docker inspect -f '{{.State.Running}}' "$(c "$1")" 2>/dev/null)" = "true" ] || break
		sleep 1
	done
	echo "        last log lines of $(c "$1"):"
	docker logs "$(c "$1")" 2>&1 | tail -6 | cut -c1-300 | sed 's/^/        /'
	return 1
}
es() { # es <n> <method> <path> [json body]
	local n=$1 method=$2 path=$3
	if [ $# -ge 4 ]; then
		docker exec "$(c "$n")" curl -s -m 30 -u "elastic:$PASSWORD" -X "$method" \
			-H 'Content-Type: application/json' "http://127.0.0.1:9200$path" -d "$4"
	else
		docker exec "$(c "$n")" curl -s -m 30 -u "elastic:$PASSWORD" -X "$method" "http://127.0.0.1:9200$path"
	fi
}
# The cluster as node <n> sees it has <count> nodes and is <colour> (or better).
wait_cluster() { # wait_cluster <n> <count> <green|yellow> [seconds]
	local health
	for _ in $(seq 1 "${4:-120}"); do
		health=$(es "$1" GET "/_cluster/health?filter_path=status,number_of_nodes,relocating_shards,initializing_shards")
		if [ "$(json "d['number_of_nodes']" <<<"$health")" = "$2" ] &&
			[ "$(json "d['relocating_shards']+d['initializing_shards']" <<<"$health")" = "0" ]; then
			case "$3:$(json "d['status']" <<<"$health")" in green:green | yellow:green | yellow:yellow) return 0 ;; esac
		fi
		sleep 1
	done
	echo "        cluster as es-$1 sees it: $health"
	return 1
}
# Indices with a shard that has no started copy on <node name>, as node <n> lists them.
not_on() { # not_on <n> <node name>
	es "$1" GET "/_cat/shards?format=json&h=index,shard,state,node" | python3 -c "
import sys, json
held = {}
for s in json.load(sys.stdin):
    k = (s['index'], s['shard'])
    held[k] = held.get(k, False) or (s['state'] == 'STARTED' and s['node'] == '$2')
print(' '.join(sorted({k[0] for k, v in held.items() if not v})))"
}
wait_role() { # wait_role <n> <status> [seconds]
	for _ in $(seq 1 "${3:-60}"); do
		[ "$(http_status "$1" http://127.0.0.1:8080/role)" = "$2" ] && return 0
		sleep 1
	done
	echo "        /role on es-$1: $(docker exec "$(c "$1")" curl -s -m 5 http://127.0.0.1:8080/role)"
	return 1
}
count() { es "$1" GET "/$2/_count" | json "d['count']"; } # count <n> <index>

docker network create --label "$LABEL" "$NET" >/dev/null
for n in 1 2 3 4; do platform_volume "$(c "$n")"; done

echo "== a single node with data"
alone 1
check "/health answers 200" wait_healthy 1
es 1 PUT "/books/_doc/1?refresh=true" '{"title":"Dom Casmurro","year":1899}' >/dev/null
es 1 PUT "/solo" '{"settings":{"number_of_replicas":0}}' >/dev/null
es 1 PUT "/solo/_doc/1?refresh=true" '{"kept":"on one node"}' >/dev/null
BULK=$(for i in $(seq 1 300); do printf '{"index":{}}\n{"n":%d}\n' "$i"; done)
docker exec -i "$(c 1)" curl -s -u "elastic:$PASSWORD" -H 'Content-Type: application/x-ndjson' \
	-X POST "http://127.0.0.1:9200/many/_bulk?refresh=true" --data-binary @- <<<"$BULK" >/dev/null
is "300 documents are in" "$(count 1 many)" "300"
is "it answers /tls/sign with 404" "$(http_status 1 http://127.0.0.1:8080/tls/sign -X POST -d '{}')" "404"
docker stop -t 60 "$(c 1)" >/dev/null
docker rm "$(c 1)" >/dev/null

echo "== the same node, as the first node of a cluster"
first 1 "$ALL"
check "/health answers 200 while it is still the only node" wait_healthy 1
check "/role answers 200: it holds everything" wait_role 1 200
is "the password still gets in" "$(http_status 1 http://127.0.0.1:9200/ -u "elastic:$PASSWORD")" "200"
is "a request to sign with no token is refused" \
	"$(http_status 1 http://127.0.0.1:8080/tls/sign -X POST -d '{}')" "401"
is "and with a wrong one" \
	"$(http_status 1 http://127.0.0.1:8080/tls/sign -X POST -H 'Authorization: Bearer nope' -d '{}')" "401"
is "the CA key stays root's, in a directory the server cannot enter" \
	"$(docker exec "$(c 1)" bash -c 'stat -c "%u %a" /usr/share/elasticsearch/data/railway-wrapper/tls /usr/share/elasticsearch/data/railway-wrapper/tls/ca.key | tr "\n" " "')" \
	"0 700 0 600 "
is "the server's user cannot read it" \
	"$(docker exec --user 1000:0 "$(c 1)" bash -c 'cat /usr/share/elasticsearch/data/railway-wrapper/tls/ca.key >/dev/null 2>&1 && echo read || echo denied')" "denied"
is "it does not take its volume for an empty one" \
	"$(docker logs "$(c 1)" 2>&1 | grep -c "this volume has never held a cluster")" "0"
grep -q "single-node" <<<"$(es 1 GET "/_nodes/_local/settings?filter_path=nodes.*.settings.discovery")" &&
	fail "the node is no longer a single-node one" || pass "the node is no longer a single-node one"

echo "== two more nodes join, on empty volumes"
member 2 "$ALL"
member 3 "$ALL"
check "node 2 is healthy" wait_healthy 2
check "node 3 is healthy" wait_healthy 3
check "three nodes, green" wait_cluster 1 3 green
is "three voters" \
	"$(es 1 GET "/_cluster/state/metadata?filter_path=metadata.cluster_coordination.last_committed_config" | json "len(d['metadata']['cluster_coordination']['last_committed_config'])")" "3"
is "the nodes are named after their services" "$(es 1 GET "/_cat/nodes?h=name" | sort | tr '\n' ' ')" "es-1 es-2 es-3 "
is "the transport port speaks TLS" \
	"$(docker exec "$(c 2)" bash -c 'echo | openssl s_client -connect es-1:9300 -CAfile /usr/share/elasticsearch/config/railway-tls/ca.crt 2>/dev/null | grep -c "Verify return code: 0"')" "1"
is "the documents are read through another node" "$(count 2 many)" "300"
is "the password gets in on a node that joined" "$(http_status 3 http://127.0.0.1:9200/ -u "elastic:$PASSWORD")" "200"
is "a wrong one does not" "$(http_status 3 http://127.0.0.1:9200/ -u elastic:wrong-password)" "401"
is "a node that joined answers /tls/sign with 404" "$(http_status 2 http://127.0.0.1:8080/tls/sign -X POST -d '{}')" "404"
is "the first node holds a copy of every shard" "$(not_on 1 es-1)" ""
is "the index with no replica is still on the first node" \
	"$(es 1 GET "/_cat/shards/solo?h=node" | tr -d ' \n')" "es-1"
check "/role is 200 on the first node" wait_role 1 200
is "and 503 on another" "$(http_status 2 http://127.0.0.1:8080/role)" "503"
es 2 PUT "/wide" '{"settings":{"number_of_shards":4}}' >/dev/null
es 2 PUT "/late/_doc/1?refresh=true" '{"written":"through node 2"}' >/dev/null
check "indices created in the cluster settle" wait_cluster 1 3 green
is "the first node holds a copy of those too" "$(not_on 1 es-1)" ""
es 2 PUT "/elsewhere" '{"settings":{"number_of_replicas":0,"index.routing.allocation.exclude._name":"es-1"}}' >/dev/null
check "an index with its only copy on another node turns /role to 503 on the first" wait_role 1 503
grep -q elsewhere <<<"$(docker exec "$(c 1)" curl -s -m 5 http://127.0.0.1:8080/role)" &&
	pass "and /role names the index" || fail "and /role names the index"
es 2 DELETE "/elsewhere" >/dev/null
check "/role is 200 again once that index is gone" wait_role 1 200

echo "== a node whose certificate comes from another CA"
platform_volume "$(c rogue)"
first rogue "$ALL"
refused=""
for _ in $(seq 1 120); do
	refused=$(docker logs "$(c 1)" 2>&1 | grep -iE "certificate|handshake" | grep -ciE "unknown|trust|bad_certificate|PKIX")
	[ "$refused" != "0" ] && break
	sleep 1
done
[ "$refused" != "0" ] && pass "the first node logs the refused handshake" || {
	fail "the first node logs the refused handshake"
	docker logs "$(c rogue)" 2>&1 | tail -4 | cut -c1-400 | sed 's/^/        /'
}
is "its own log says an empty volume does not start a cluster" \
	"$(docker logs "$(c rogue)" 2>&1 | grep -c "this volume has never held a cluster")" "1"
is "it is not a member" "$(es 1 GET "/_cat/nodes?h=name" | sort | tr '\n' ' ')" "es-1 es-2 es-3 "
is "and is not healthy" "$(http_status rogue http://127.0.0.1:8080/health)" "503"
docker rm -f "$(c rogue)" >/dev/null
docker volume rm "$(c rogue)" >/dev/null

echo "== the edge"
docker run -d --label "$LABEL" --name "$PREFIX-edge" --network "$NET" --network-alias es-ha \
	-e ELASTICSEARCH_MODE=edge -e ELASTICSEARCH_NODES=es-1,es-2,es-3 -e HAPROXY_CHECK_INTERVAL=1s "$IMAGE" >/dev/null
through_edge() { # through_edge <path>: status of a request from node 3 through the edge
	docker exec "$(c 3)" curl -s -m 10 -o /dev/null -w '%{http_code}' -u "elastic:$PASSWORD" "http://es-ha:9200$1"
}
edge_up() {
	for _ in $(seq 1 30); do
		[ "$(through_edge /)" = "200" ] && return 0
		sleep 1
	done
	docker logs "$PREFIX-edge" 2>&1 | tail -5 | sed 's/^/        /'
	return 1
}
check "a request through the edge is answered" edge_up
is "the stats page answers" "$(docker exec "$(c 3)" curl -s -m 5 -o /dev/null -w '%{http_code}' http://es-ha:8404/stats)" "200"
is "requests are spread over the three nodes" \
	"$(for _ in 1 2 3 4 5 6; do docker exec "$(c 3)" curl -s -m 10 -u "elastic:$PASSWORD" "http://es-ha:9200/?filter_path=name" | json "d['name']"; done | sort -u | wc -l | tr -d ' ')" "3"

echo "== a node that joined dies and comes back"
docker kill "$(c 2)" >/dev/null
sleep 4
is "the edge still answers" "$(through_edge /many/_count)" "200"
is "every document is still there" "$(count 1 many)" "300"
# A check of a host that is gone ends at its timeout, twice, before the
# server counts as down.
for _ in $(seq 1 30); do
	grep -q "node2 is DOWN" <<<"$(docker logs "$PREFIX-edge" 2>/dev/null)" && break
	sleep 1
done
grep -q "node2 is DOWN" <<<"$(docker logs "$PREFIX-edge" 2>/dev/null)" &&
	pass "the edge's log says the node is down" || fail "the edge's log says the node is down"
is "and says it once" "$(docker logs "$PREFIX-edge" 2>/dev/null | grep -c "node2 is DOWN")" "1"
is "with nothing on stderr, where a platform reads errors" "$(docker logs "$PREFIX-edge" 2>&1 >/dev/null | wc -l | tr -d ' ')" "0"
docker start "$(c 2)" >/dev/null
check "it is healthy again" wait_healthy 2
check "three nodes, green" wait_cluster 1 3 green
is "it asked for its certificate once" "$(docker logs "$(c 2)" 2>&1 | grep -c "installed a certificate from the cluster's CA")" "1"

echo "== the first node dies and comes back"
docker kill "$(c 1)" >/dev/null
sleep 4
written=000
for _ in $(seq 1 30); do
	written=$(docker exec "$(c 3)" curl -s -m 10 -o /dev/null -w '%{http_code}' -u "elastic:$PASSWORD" -X PUT \
		-H 'Content-Type: application/json' "http://es-ha:9200/books/_doc/2?refresh=true" -d '{"title":"Quincas Borba"}')
	[ "$written" = "201" ] && break
	sleep 1
done
is "a write through the edge is taken without it" "$written" "201"
is "the other two still have a master" "$(es 2 GET "/_cluster/health?filter_path=number_of_nodes" | json "d['number_of_nodes']")" "2"
docker start "$(c 1)" >/dev/null
check "it is healthy again" wait_healthy 1
check "three nodes, green" wait_cluster 1 3 green
check "/role is 200 on it once its copies are back" wait_role 1 200 120
is "the document written while it was away is on it" "$(es 1 GET "/books/_doc/2?preference=_local" | json "d['_source']['title']")" "Quincas Borba"

echo "== a fourth node joins, then is removed with its volume"
member 4 "$ALL,es-4"
check "node 4 is healthy" wait_healthy 4
check "four nodes, green" wait_cluster 1 4 green
docker rm -f "$(c 4)" >/dev/null
docker volume rm "$(c 4)" >/dev/null
check "three nodes again, green" wait_cluster 1 3 green 180
is "every document is still there" "$(count 1 many)" "300"
check "/role is 200 on the first node" wait_role 1 200 120

echo "== the way back: the other nodes and their volumes are deleted, the first starts on its own"
docker rm -f "$PREFIX-edge" "$(c 2)" "$(c 3)" >/dev/null
docker volume rm "$(c 2)" "$(c 3)" >/dev/null
docker stop -t 60 "$(c 1)" >/dev/null
docker rm "$(c 1)" >/dev/null
alone 1
check "/health answers 200" wait_healthy 1
LOGS=$(docker logs "$(c 1)" 2>&1)
grep -q "this node is the whole cluster again" <<<"$LOGS" && pass "the log says the node was made the whole cluster" ||
	fail "the log says the node was made the whole cluster"
is "one node" "$(es 1 GET "/_cat/nodes?h=name" | wc -l | tr -d ' ')" "1"
is "one voter" \
	"$(es 1 GET "/_cluster/state/metadata?filter_path=metadata.cluster_coordination.last_committed_config" | json "len(d['metadata']['cluster_coordination']['last_committed_config'])")" "1"
for _ in $(seq 1 60); do
	[ "$(es 1 GET "/_cluster/health?filter_path=status" | json "d['status']")" != "red" ] && break
	sleep 1
done
is "no index is red" "$(es 1 GET "/_cat/indices?h=health" | grep -c red)" "0"
is "the 300 documents are there" "$(count 1 many)" "300"
is "the index with no replica is there" "$(es 1 GET "/solo/_doc/1" | json "d['_source']['kept']")" "on one node"
is "both books are there" "$(count 1 books)" "2"
is "the document written through node 2 is there" "$(es 1 GET "/late/_doc/1" | json "d['_source']['written']")" "through node 2"
is "/role is 200" "$(http_status 1 http://127.0.0.1:8080/role)" "200"
is "it answers /tls/sign with 404 again" "$(http_status 1 http://127.0.0.1:8080/tls/sign -X POST -d '{}')" "404"
docker restart -t 60 "$(c 1)" >/dev/null
check "a second start on its own needs no repair" wait_healthy 1
is "and makes none" "$(docker logs "$(c 1)" 2>&1 | grep -c "this node is the whole cluster again")" "1"

echo "== and a cluster again, on new volumes"
docker stop -t 60 "$(c 1)" >/dev/null
docker rm "$(c 1)" >/dev/null
platform_volume "$(c 2)"
platform_volume "$(c 3)"
first 1 "$ALL"
member 2 "$ALL"
member 3 "$ALL"
check "node 1 is healthy" wait_healthy 1
check "node 2 is healthy" wait_healthy 2
check "node 3 is healthy" wait_healthy 3
check "three nodes, green" wait_cluster 1 3 green
is "the 300 documents are read through a new node" "$(count 3 many)" "300"
is "the first node holds a copy of every shard" "$(not_on 1 es-1)" ""
for n in 1 2 3; do
	LOGS=$(docker logs "$(c "$n")" 2>&1)
	is "no error line in the log of node $n" \
		"$(grep -c '"level":"error"' <<<"$LOGS")" "0"
	grep -q "$PASSWORD" <<<"$LOGS" && fail "the password is not in the log of node $n" || pass "the password is not in the log of node $n"
done

echo
if [ "$FAILURES" -eq 0 ]; then
	echo "all scenarios passed"
else
	echo "$FAILURES check(s) failed"
	exit 1
fi
