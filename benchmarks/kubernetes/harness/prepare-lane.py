import pathlib

from common import create, k

create(
    "Pod",
    "clone",
    dict(
        restartPolicy="Never",
        automountServiceAccountToken=False,
        containers=[
            dict(
                image="busybox:musl",
                name="clone",
                command=[
                    "sh",
                    "-ec",
                    'mkdir -p /lane/work; cp -a /src/tools /src/A /lane/work/; df -h /lane; grep " /lane " /proc/self/mountinfo',
                ],
                resources=dict(
                    requests={"memory": "100Mi", "cpu": "100m"},
                    limits={"memory": "1Gi", "ephemeral-storage": "64Mi"},
                ),
                securityContext=dict(seccompProfile=dict(type="RuntimeDefault")),
                volumeMounts=[
                    dict(name="data", mountPath="/src", subPath="work", readOnly=True),
                    dict(name="other", mountPath="/lane"),
                ],
            )
        ],
        volumes=[
            dict(name="data", persistentVolumeClaim=dict(claimName="bench")),
            dict(name="other", persistentVolumeClaim=dict(claimName="second")),
        ],
    ),
)
k("wait", "pod/clone", "--for=jsonpath={.status.phase}=Succeeded", "--timeout=180s")
report = k("logs", "clone")
pathlib.Path("device2").write_text(
    next(line.split()[2] for line in report.splitlines() if " /lane " in line)
)
k("delete", "pod/clone")
