import os
import re
from pathlib import Path

context = os.environ["BENCH_CONTEXT"]
namespace = os.environ["BENCH_NAMESPACE"]
if (
    not context
    or not re.fullmatch(r"[a-z0-9][a-z0-9-]*[a-z0-9]", namespace)
    or namespace.startswith("kube-")
    or namespace == "default"
):
    raise ValueError("use a dedicated benchmark namespace")
cpu_limit = os.getenv("BENCH_CPU_LIMIT", "")
if cpu_limit not in ("", "4"):
    raise ValueError("only the uncapped and 4-CPU series are defined")


def device():
    return Path("device").read_text().strip()
