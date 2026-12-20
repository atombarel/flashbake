import json

from common import k
from settings import namespace


def disk(label):
    node = k("get", "nodes", "-o", "jsonpath={.items[0].metadata.name}")
    stats = json.loads(k("get", "--raw", f"/api/v1/nodes/{node}/proxy/stats/summary"))
    fs = stats["node"]["fs"]
    image = stats["node"]["runtime"]["imageFs"]
    roots = [
        c["rootfs"]
        for p in stats["pods"]
        if p["podRef"]["namespace"] == namespace and p["podRef"]["name"] == "job"
        for c in p["containers"]
        if "rootfs" in c
    ]
    with open("disk.jsonl", "a") as f:
        f.write(
            json.dumps([label, fs["availableBytes"], image["availableBytes"], roots])
            + "\n"
        )
    if (
        fs["availableBytes"] < 9e9
        or image["availableBytes"] < 50e9
        or any(r["capacityBytes"] != image["capacityBytes"] for r in roots)
    ):
        raise RuntimeError("check disk")
    return roots
