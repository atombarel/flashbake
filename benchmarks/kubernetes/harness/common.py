import json
import pathlib
import subprocess as sp

from settings import context, cpu_limit, namespace


def k(*args, data=None):
    if pathlib.Path("STOP").exists():
        raise RuntimeError("safety stop")
    if (
        not pathlib.Path("owner").exists()
        or sp.check_output(
            [
                "kubectl",
                "--context",
                context,
                "get",
                "namespace",
                namespace,
                "-o",
                "jsonpath={.metadata.uid}",
            ],
            text=True,
        )
        != pathlib.Path("owner").read_text().strip()
    ):
        raise RuntimeError("namespace ownership mismatch")
    return sp.check_output(
        ["kubectl", "--context", context, "-n", namespace, *args], input=data, text=True
    )


def create(kind, name, spec, api="v1"):
    print(
        k(
            "create",
            "-f",
            "-",
            data=json.dumps(
                dict(
                    apiVersion=api,
                    kind=kind,
                    metadata=dict(name=name, labels=dict(app=name)),
                    spec=spec,
                )
            ),
        ),
        flush=True,
    )


def pod(name, image, cmd, mounts, priv=False, env=None):
    c = dict(
        image=image,
        name=name,
        env=[dict(name=a, value=b) for a, b in (env or {}).items()],
        resources=dict(
            requests={
                "memory": "256Mi",
                "cpu": ("50m" if name in ("registry", "seed") else "500m"),
                "ephemeral-storage": "32Mi",
            },
            limits={
                "memory": "8Gi",
                "ephemeral-storage": ("8Gi" if name == "job" and not priv else "128Mi"),
            },
        ),
        securityContext=dict(privileged=True)
        if priv
        else dict(seccompProfile=dict(type="RuntimeDefault")),
        volumeMounts=[
            dict(name="data", mountPath=a, subPath=b) for a, b in mounts.items()
        ],
    )
    if name == "job" and cpu_limit:
        c["resources"]["limits"]["cpu"] = cpu_limit
    if cmd:
        c["command"] = cmd
    create(
        "Pod",
        name,
        dict(
            restartPolicy="Never",
            automountServiceAccountToken=False,
            containers=[c],
            volumes=[dict(name="data", persistentVolumeClaim=dict(claimName="bench"))],
        ),
    )


if __name__ == "__main__":
    create(
        "NetworkPolicy",
        "local-only",
        {
            "podSelector": {"matchLabels": {"app": "registry"}},
            "policyTypes": ["Ingress"],
            "ingress": [{"from": [{"podSelector": {}}]}],
        },
        "networking.k8s.io/v1",
    )
    create(
        "Service", "reg", dict(selector=dict(app="registry"), ports=[dict(port=5000)])
    )
    pod("registry", "registry:2", None, {"/var/lib/registry": "registry"})
    pod(
        "seed",
        "node:22-bookworm-slim",
        ["sleep", "infinity"],
        {"/data": "work", "/tmp": "temp"},
        env={"HOME": "/data", "npm_config_cache": "/data/npm"},
    )
host = k("get", "service", "reg", "-o", "jsonpath={.spec.clusterIP}").strip() + ":5000"


def daemon(name):
    pod(
        name,
        "docker:29.10.2-dind@sha256:2e5afaf0dca61bfd7da2939d4d446772b9fdcd2f9da0d18a4613d4a454dfb30c",
        ["sh", "-ec", "sleep infinity"],
        {
            "/data": "work",
            "/var/lib/docker": "state/docker",
            "/var/lib/containerd": "state/containerd",
            "/tmp": "state/tmp",
        },
        True,
        {"HOME": "/data", "DOCKER_TLS_CERTDIR": ""},
    )
    print(k("wait", "pod/" + name, "--for=condition=Ready", "--timeout=100s"))
