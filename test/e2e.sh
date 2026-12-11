#!/usr/bin/env bash
# End-to-end test of the Elasticsearch wrapper image as a single node.
#
#   test/e2e.sh                 build the image, then run every scenario
#   IMAGE=<tag> test/e2e.sh     run against an image that is already built
#
# Every container and volume carries the label and name prefix below and is
# removed on exit. Nothing else on the Docker host is touched.
set -uo pipefail

cd "$(dirname "$0")/.."

PREFIX="esw-e2e-$$"
LABEL="elasticsearch-wrapper-e2e=$$"
PASSWORD="e2e-password"
ROTATED="e2e-rotated-password"
FAILURES=0
# Small on purpose: the test host is shared. The default (1g) has its own check.
HEAP="${HEAP:-512m}"

if [ -z "${IMAGE:-}" ]; then
	IMAGE="elasticsearch-wrapper-e2e:local"
	docker build -q --label "$LABEL" \
		--build-arg "ELASTICSEARCH_VERSION=${ELASTICSEARCH_VERSION:-9.6.0}" \
		-f elasticsearch-wrapper/Dockerfile -t "$IMAGE" . >/dev/null || exit 1
fi

cleanup() {
	docker ps -aq --filter "label=$LABEL" | xargs -r docker rm -f >/dev/null 2>&1 || true
	docker volume ls -q --filter "label=$LABEL" | xargs -r docker volume rm >/dev/null 2>&1 || true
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

# A volume the way a platform hands one over: empty but for the filesystem's
# own directory, everything owned by root.
platform_volume() { # platform_volume <name>
	docker volume create --label "$LABEL" "$1" >/dev/null
	docker run --rm --label "$LABEL" -v "$1:/v" --user 0:0 --entrypoint bash "$IMAGE" \
		-c 'chown 0:0 /v && chmod 755 /v && mkdir -p /v/lost+found && chmod 700 /v/lost+found' >/dev/null
}

start() { # start <name> <volume> [docker run args...]
	local name=$1 volume=$2
	shift 2
	# The disk check is off because the test host's disk is nearly full, and a
	# node above its high watermark assigns no shard. It reaches the server as
	# a setting of the user's, which the wrapper must leave alone.
	docker run -d --label "$LABEL" --name "$name" -v "$volume:/usr/share/elasticsearch/data" \
		-e "ELASTICSEARCH_HEAP=$HEAP" -e cluster.routing.allocation.disk.threshold_enabled=false \
		"$@" "$IMAGE" >/dev/null
}

http_status() { # http_status <container> <url> [curl args...]
	local container=$1 url=$2
	shift 2
	docker exec "$container" curl -s -o /dev/null -w '%{http_code}' "$@" "$url"
}

wait_healthy() { # wait_healthy <container> [seconds]
	for _ in $(seq 1 "${2:-180}"); do
		[ "$(http_status "$1" http://127.0.0.1:8080/health)" = "200" ] && return 0
		[ "$(docker inspect -f '{{.State.Running}}' "$1" 2>/dev/null)" = "true" ] || break
		sleep 1
	done
	echo "        last log lines of $1:"
	docker logs "$1" 2>&1 | tail -5 | cut -c1-240 | sed 's/^/        /'
	return 1
}

# /health says the node answers and the password is in effect. The shards of
# an index that was already there start a moment later, and a read before
# that is a 503: wait for the colour /health reports to leave red.
wait_assigned() { # wait_assigned <container>
	for _ in $(seq 1 60); do
		docker exec "$1" curl -s http://127.0.0.1:8080/health | grep -Eq '"cluster":"(green|yellow)"' && return 0
		sleep 1
	done
	return 1
}

es() { # es <container> <password> <method> <path> [json body]
	local container=$1 password=$2 method=$3 path=$4
	if [ $# -ge 5 ]; then
		docker exec "$container" curl -s -u "elastic:$password" -X "$method" \
			-H 'Content-Type: application/json' "http://127.0.0.1:9200$path" -d "$5"
	else
		docker exec "$container" curl -s -u "elastic:$password" -X "$method" "http://127.0.0.1:9200$path"
	fi
}

json() { # json <python expression over d>: reads JSON on stdin
	python3 -c "import sys,json; d=json.load(sys.stdin); print($1)"
}

VOLUME="$PREFIX-data"
platform_volume "$VOLUME"

echo "== no password"
output=$(docker run --rm --label "$LABEL" "$IMAGE" 2>&1) && status=0 || status=$?
[ "$status" -ne 0 ] && pass "the container refuses to start" || fail "the container refuses to start"
grep -q "ELASTIC_PASSWORD must be set" <<<"$output" && pass "the log says why" || fail "the log says why"
# A platform that runs its own init leaves tini as PID 2 (Railway does).
output=$(docker run --rm --init --label "$LABEL" "$IMAGE" 2>&1) || true
grep -qi "tini" <<<"$output" && fail "under another init, tini has nothing to complain about" ||
	pass "under another init, tini has nothing to complain about"
output=$(docker run --rm --label "$LABEL" -e ELASTIC_PASSWORD=abc "$IMAGE" 2>&1) && status=0 || status=$?
[ "$status" -ne 0 ] && grep -q "at least 6 characters" <<<"$output" &&
	pass "a password the server would refuse is refused at start" ||
	fail "a password the server would refuse is refused at start"
output=$(docker run --rm --label "$LABEL" -e "ELASTIC_PASSWORD=$PASSWORD" -e ELASTICSEARCH_HEAP=lots "$IMAGE" 2>&1) && status=0 || status=$?
[ "$status" -ne 0 ] && grep -q "ELASTICSEARCH_HEAP must be a size" <<<"$output" &&
	pass "a heap that is not a size is refused" || fail "a heap that is not a size is refused"

echo "== first boot on a root-owned volume"
A="$PREFIX-a"
start "$A" "$VOLUME" -e "ELASTIC_PASSWORD=$PASSWORD" -e xpack.security.enabled=false
for _ in $(seq 1 20); do
	EARLY=$(http_status "$A" http://127.0.0.1:8080/health)
	[ "$EARLY" != "000" ] && break
	sleep 0.2
done
is "/health answers 503 before the node is up" "$EARLY" "503"
check "/health answers 200" wait_healthy "$A"
is "/health names the cluster's colour" \
	"$(docker exec "$A" curl -s http://127.0.0.1:8080/health | json "d['status'], d['cluster'] in ('green','yellow')")" "ok True"
is "/role answers 200 primary" \
	"$(docker exec "$A" curl -s -w ' %{http_code}' http://127.0.0.1:8080/role)" '{"role":"primary"} 200'
is "the API answers over plain HTTP with the password" "$(http_status "$A" http://127.0.0.1:9200/ -u "elastic:$PASSWORD")" "200"
is "a wrong password is refused" "$(http_status "$A" http://127.0.0.1:9200/ -u elastic:wrong-password)" "401"
is "no password is refused, though the user asked for security off" "$(http_status "$A" http://127.0.0.1:9200/)" "401"
# Captured first: with pipefail, a grep that stops at its first match fails
# the pipe it reads from.
LOGS=$(docker logs "$A" 2>&1)
grep -q '"setting":"xpack.security.enabled"' <<<"$LOGS" &&
	pass "the log says the setting is not the user's to change" ||
	fail "the log says the setting is not the user's to change"
is "the server runs as the image's user" \
	"$(docker exec "$A" bash -c 'ps -o uid= -p "$(pgrep -f org.elasticsearch.server/org.elasticsearch.bootstrap.Elasticsearch | head -1)" | tr -d " "')" "1000"
is "the volume and what the filesystem left in it belong to that user" \
	"$(docker exec "$A" bash -c 'stat -c %u /usr/share/elasticsearch/data /usr/share/elasticsearch/data/lost+found | sort -u')" "1000"
# The server creates its security index on its own a few seconds into a
# first boot and refuses `elastic` meanwhile; /health says 200 only once the
# index is there and loaded. Whichever of the two created it: the wrapper by
# storing the password, or the server first, in which case the variable's
# value already gets in as the bootstrap password and nothing is replaced.
is "the security index is loaded by the time /health says 200" \
	"$(es "$A" "$PASSWORD" GET "/_cluster/health/.security*?expand_wildcards=open,hidden&filter_path=active_primary_shards" | json "d['active_primary_shards']")" "1"
is "a first boot never says a password was replaced" \
	"$(docker logs "$A" 2>&1 | grep -c "was replaced by it")" "0"
NODE=$(es "$A" "$PASSWORD" GET "/_nodes/_local/jvm,settings?filter_path=nodes.*.jvm.mem.heap_max_in_bytes,nodes.*.settings.discovery.type,nodes.*.settings.cluster.routing.allocation.disk.threshold_enabled")
is "the heap is the one asked for" "$(json "[n['jvm']['mem']['heap_max_in_bytes']//2**20 for n in d['nodes'].values()][0]" <<<"$NODE")" "512"
is "the node is a single node" "$(json "[n['settings']['discovery']['type'] for n in d['nodes'].values()][0]" <<<"$NODE")" "single-node"
is "a setting of the user's reaches the server" \
	"$(json "[n['settings']['cluster']['routing']['allocation']['disk']['threshold_enabled'] for n in d['nodes'].values()][0]" <<<"$NODE")" "false"
# The node writes its own licence a moment after it forms its cluster.
licence() { es "$A" "$PASSWORD" GET /_license | json "d['license']['type']" 2>/dev/null; }
for _ in $(seq 1 30); do
	[ "$(licence)" = "basic" ] && break
	sleep 1
done
is "the licence is Elastic's free one" "$(licence)" "basic"
is "no certificate was generated into the container" \
	"$(docker exec "$A" bash -c 'ls /usr/share/elasticsearch/config/certs 2>/dev/null | wc -l | tr -d " "')" "0"

echo "== documents"
is "a document is indexed" "$(es "$A" "$PASSWORD" PUT "/books/_doc/1?refresh=true" '{"title":"Dom Casmurro","year":1899}' | json "d['result']")" "created"
is "and found by a search" "$(es "$A" "$PASSWORD" GET "/books/_search?q=title:casmurro" | json "d['hits']['total']['value']")" "1"

echo "== logs"
LOGS=$(docker logs "$A" 2>&1)
is "every line is JSON with a level and a message" \
	"$(python3 -c "
import sys, json
bad = 0
for line in sys.stdin:
    line = line.strip()
    if not line: continue
    try:
        d = json.loads(line)
        if str(d.get('level')).lower() not in ('error', 'warn', 'info', 'debug') or 'message' not in d: bad += 1
    except ValueError:
        bad += 1
print(bad)" <<<"$LOGS")" "0"
grep -q '"log.level"' <<<"$LOGS" && fail "no line keeps the server's own level key" || pass "no line keeps the server's own level key"
grep -q '"logger":"org.elasticsearch' <<<"$LOGS" && pass "server lines name their logger" || fail "server lines name their logger"
grep -q "$PASSWORD" <<<"$LOGS" && fail "the password is not in the log" || pass "the password is not in the log"

echo "== another program"
is "a command that is not the server runs as the image's user" \
	"$(docker run --rm --label "$LABEL" "$IMAGE" bash -c 'id -u')" "1000"

echo "== the password is changed behind the wrapper's back, then the container restarts"
es "$A" "$PASSWORD" POST /_security/user/elastic/_password '{"password":"set-through-the-api"}' >/dev/null
is "the variable's value is now refused" "$(http_status "$A" http://127.0.0.1:9200/ -u "elastic:$PASSWORD")" "401"
docker restart -t 60 "$A" >/dev/null
check "/health answers 200 after the restart" wait_healthy "$A"
is "the variable's value gets in again" "$(http_status "$A" http://127.0.0.1:9200/ -u "elastic:$PASSWORD")" "200"
is "the other password is refused" "$(http_status "$A" http://127.0.0.1:9200/ -u elastic:set-through-the-api)" "401"
LOGS=$(docker logs "$A" 2>&1)
grep -q "was replaced by it" <<<"$LOGS" && pass "the log says the password was replaced" || fail "the log says the password was replaced"

echo "== graceful stop"
docker stop -t 60 "$A" >/dev/null
is "SIGTERM ends the container with exit 0" "$(docker inspect -f '{{.State.ExitCode}}' "$A")" "0"
docker rm "$A" >/dev/null

echo "== second boot, same volume, new password"
B="$PREFIX-b"
start "$B" "$VOLUME" -e "ELASTIC_PASSWORD=$ROTATED"
check "/health answers 200" wait_healthy "$B"
is "the new password works" "$(http_status "$B" http://127.0.0.1:9200/ -u "elastic:$ROTATED")" "200"
is "the old password is refused" "$(http_status "$B" http://127.0.0.1:9200/ -u "elastic:$PASSWORD")" "401"
check "the shards come back" wait_assigned "$B"
is "the document survives" "$(es "$B" "$ROTATED" GET /books/_doc/1 | json "d['_source']['title']")" "Dom Casmurro"

echo "== the server dies on its own"
docker exec "$B" bash -c 'kill -9 "$(pgrep -f org.elasticsearch.server/org.elasticsearch.bootstrap.Elasticsearch | head -1)"'
for _ in $(seq 1 30); do
	[ "$(docker inspect -f '{{.State.Running}}' "$B")" = "false" ] && break
	sleep 1
done
code=$(docker inspect -f '{{.State.ExitCode}}' "$B")
[ "$(docker inspect -f '{{.State.Running}}' "$B")" = "false" ] && [ "$code" != "0" ] &&
	pass "the container exits with a failure ($code)" || fail "the container exits with a failure ($code)"
docker rm "$B" >/dev/null

echo "== third boot, after the kill, with the default heap and the user's own JVM flag"
C="$PREFIX-c"
docker run -d --label "$LABEL" --name "$C" -v "$VOLUME:/usr/share/elasticsearch/data" \
	-e "ELASTIC_PASSWORD=$ROTATED" -e cluster.routing.allocation.disk.threshold_enabled=false \
	-e ES_JAVA_OPTS=-Dwrapper.e2e=1 "$IMAGE" -E cluster.name=from-the-command-line >/dev/null
check "/health answers 200 after a kill -9" wait_healthy "$C"
check "the shards come back after the kill" wait_assigned "$C"
is "the document survives the kill" "$(es "$C" "$ROTATED" GET /books/_doc/1 | json "d['_source']['year']")" "1899"
JVM=$(es "$C" "$ROTATED" GET "/_nodes/_local/jvm?filter_path=nodes.*.jvm.mem.heap_max_in_bytes,nodes.*.jvm.input_arguments")
is "the default heap is 1 GB" "$(json "[n['jvm']['mem']['heap_max_in_bytes']//2**20 for n in d['nodes'].values()][0]" <<<"$JVM")" "1024"
is "the user's JVM flag is kept next to it" "$(json "['-Dwrapper.e2e=1' in n['jvm']['input_arguments'] for n in d['nodes'].values()][0]" <<<"$JVM")" "True"
is "a server flag on the command line reaches the server" "$(es "$C" "$ROTATED" GET / | json "d['cluster_name']")" "from-the-command-line"

echo
if [ "$FAILURES" -eq 0 ]; then
	echo "all scenarios passed"
else
	echo "$FAILURES check(s) failed"
	exit 1
fi
