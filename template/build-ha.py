#!/usr/bin/env python3
"""Writes template/elasticsearch-ha.json, the overlay that turns the single
Elasticsearch service into a cluster: the service itself as the first node,
two more nodes and the HAProxy edge.

The slot ids are fixed so the file is stable across runs.
"""
import json
import pathlib

IMAGE = "ghcr.io/paulocsanz/elasticsearch-ha:9.6"
ICON = "https://devicons.railway.app/i/elasticsearch.svg"
MOUNT = "/usr/share/elasticsearch/data"
# The single-node template this cluster goes back to.
STANDALONE_CODE = "6xF-X4"
ROOT = "Elasticsearch-1"
NODES = [ROOT, "Elasticsearch-2", "Elasticsearch-3"]
NODE_IDS = [f"4e1a57c5-3c7b-4a0e-9a53-6b2f0e5d7a0{n}" for n in (1, 2, 3)]
EDGE_ID = "4e1a57c5-3c7b-4a0e-9a53-6b2f0e5d7c01"
EDGE = "Elasticsearch HA"


def var(value, **extra):
    return {"defaultValue": value, **extra}


def root_ref(name):
    return "${{" + ROOT + "." + name + "}}"


def domain(service):
    return "${{" + service + ".RAILWAY_PRIVATE_DOMAIN}}"


# The same list on every node, itself included: a node that is added later
# gets the list of the nodes there are then, and the ones already running
# learn of it from the cluster.
seeds = ",".join(domain(n) for n in NODES)

# What the single-node template already set: kept as the service has it.
kept = {
    "ELASTIC_PASSWORD": '${{ secret(32, "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ") }}',
    "ELASTICSEARCH_HEAP": "1g",
    "ELASTICSEARCH_HOST": "${{RAILWAY_PRIVATE_DOMAIN}}",
    "ELASTICSEARCH_PORT": "9200",
    "ELASTICSEARCH_USER": "elastic",
    "ELASTICSEARCH_URL": "http://${{ELASTICSEARCH_USER}}:${{ELASTIC_PASSWORD}}@${{RAILWAY_PRIVATE_DOMAIN}}:9200",
    "RAILWAY_DEPLOYMENT_DRAINING_SECONDS": "60",
}

root_variables = {name: var(value, preserveExisting=True) for name, value in kept.items()}
root_variables.update({
    "ELASTICSEARCH_CLUSTER_ENABLED": var("true"),
    "ELASTICSEARCH_SEED_HOSTS": var(seeds),
})

node_variables = {
    name: var(root_ref(name))
    for name in [
        "ELASTIC_PASSWORD", "ELASTICSEARCH_HEAP", "ELASTICSEARCH_PORT", "ELASTICSEARCH_USER",
        "RAILWAY_DEPLOYMENT_DRAINING_SECONDS", "ELASTICSEARCH_CLUSTER_ENABLED",
    ]
}
node_variables.update({
    "ELASTICSEARCH_SEED_HOSTS": var(seeds),
    # One CA for the cluster: the first node signs this one's certificate.
    # Its absence is what makes the first node the first.
    "ELASTICSEARCH_CA_HOST": var(domain(ROOT)),
    "ELASTICSEARCH_HOST": var("${{RAILWAY_PRIVATE_DOMAIN}}"),
    "ELASTICSEARCH_URL": var(
        "http://" + root_ref("ELASTICSEARCH_USER") + ":" + root_ref("ELASTIC_PASSWORD")
        + "@${{RAILWAY_PRIVATE_DOMAIN}}:9200"
    ),
})


def node(slot_id, name, variables, **extra):
    return {
        "icon": ICON,
        "name": name,
        "deploy": {"requiredMountPath": MOUNT, "restartPolicyType": "ALWAYS"},
        "source": {"image": IMAGE},
        "variables": variables,
        "volumeMounts": {slot_id: {"mountPath": MOUNT}},
        **extra,
    }


services = {
    NODE_IDS[0]: node(
        NODE_IDS[0], ROOT, root_variables,
        clusterRole="root",
        haActiveVariable="ELASTICSEARCH_CLUSTER_ENABLED",
        revertsToTemplateCode=STANDALONE_CODE,
        clusterWiring={
            "dataNodesVariable": "ELASTICSEARCH_NODES",
            "dataNodesEntryFormat": "{host}",
            # Every node is master-eligible: fewer than three, or an even
            # number, is a cluster that one loss or one partition stops.
            "dataNodesAreQuorumVoters": True,
            "peerHostsVariable": "ELASTICSEARCH_SEED_HOSTS",
            "peerHostsEntryFormat": "{host}",
            "dataNodeHealthCheck": {"path": "/health", "port": 8080},
            # 200 only on this service, and only while it holds a copy of
            # every shard: the way back to a single node keeps it alone.
            "dataNodeRoleCheck": {"path": "/role", "port": 8080},
            "edgeHealthCheck": {"path": "/stats", "port": 8404},
        },
        haConversionConfig={
            "description": "This will convert your Elasticsearch node to a cluster: three or more nodes that each hold data and can be elected master, with HAProxy in front.",
            "replica": {
                "label": "Elasticsearch Nodes",
                "nodeLabel": "Elasticsearch",
                "description": "Added to the existing node. An odd total keeps a majority through one loss",
                "options": [2, 4],
                "defaultValue": 2,
            },
            "internal": None,
            "edge": {
                "label": "Reverse Proxies",
                "nodeLabel": "HAProxy",
                "description": "HAProxy instances spreading requests over the healthy nodes",
                "options": [1, 2],
                "defaultValue": 2,
            },
            "supportedImageMajorVersions": [9],
            "pinToMinorVersion": True,
        },
    ),
}
for slot_id, name in list(zip(NODE_IDS, NODES))[1:]:
    services[slot_id] = node(
        slot_id, name, node_variables, clusterRole="replica", parentServiceId=ROOT,
    )

services[EDGE_ID] = {
    "icon": "https://cms.railway.com/media/haproxy-icon.svg",
    "name": EDGE,
    "deploy": {"numReplicas": 2, "restartPolicyType": "ALWAYS"},
    "source": {"image": IMAGE},
    "variables": {
        "ELASTICSEARCH_MODE": var("edge"),
        "ELASTICSEARCH_NODES": var(seeds),
        "HEALTH_CHECK_PORT": var("8080"),
        "HAPROXY_MAX_CONN": var("10000"),
        "HAPROXY_TIMEOUT_CONNECT": var("10s"),
        "HAPROXY_TIMEOUT_CLIENT": var("30m"),
        "HAPROXY_TIMEOUT_SERVER": var("30m"),
        "HAPROXY_TIMEOUT_CHECK": var("3s"),
        "HAPROXY_CHECK_INTERVAL": var("3s"),
        # What a client reads: the single node's own names, on the edge.
        "ELASTIC_PASSWORD": var(root_ref("ELASTIC_PASSWORD")),
        "ELASTICSEARCH_USER": var(root_ref("ELASTICSEARCH_USER")),
        "ELASTICSEARCH_HOST": var("${{RAILWAY_PRIVATE_DOMAIN}}"),
        "ELASTICSEARCH_PORT": var("9200"),
        "ELASTICSEARCH_URL": var(
            "http://" + root_ref("ELASTICSEARCH_USER") + ":" + root_ref("ELASTIC_PASSWORD")
            + "@${{RAILWAY_PRIVATE_DOMAIN}}:9200"
        ),
    },
    "clusterRole": "edge",
    "parentServiceId": ROOT,
}

out = pathlib.Path(__file__).with_name("elasticsearch-ha.json")
out.write_text(json.dumps({"services": services}, indent=2) + "\n")
print(f"wrote {out} with {len(services)} services")
