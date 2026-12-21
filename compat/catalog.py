"""Pinned upstream projects, local fixtures and an opt-in COPY matrix."""

import shutil
from dataclasses import dataclass
from itertools import product
from pathlib import Path

import synthetic
from upstream import OFFICIAL, PROJECTS, prepare

ROOT = Path(__file__).resolve().parents[1]


@dataclass(frozen=True)
class Case:
    name: str
    suite: str
    context: str = ""
    expected: str = ""
    args: tuple = ()
    paths: tuple = ()
    dockerfile: str = ""
    fixture: str = ""


def cases():
    for name, project in PROJECTS.items():
        yield Case(
            name,
            "official" if name in OFFICIAL else "projects",
            expected=project["expected"],
            args=tuple(project["args"]),
            paths=tuple(project["paths"]),
        )

    for name, output in [
        ("hello", "bonjour"),
        ("extended", "cached"),
        ("multistage", "bonjour monde"),
        ("features", "42"),
    ]:
        yield Case(
            name,
            "core",
            "compat/cases/features" if name == "features" else "examples/" + name,
            output,
        )
    for name, output in [("npm", "local module 1000"), ("node", "uid 1000")]:
        yield Case(name, "web", "examples/" + name, output, paths=("/srv", "/app"))
    for name, output, args, paths in [
        ("golang", "hello 1.0", ("-version",), ()),
        ("nginx", "successful", ("nginx", "-t"), ("/etc/nginx", "/usr/share/nginx")),
        ("redis", "Redis server", ("redis-server", "--version"), ("/usr/local/etc/redis",)),
        ("postgres", "PostgreSQL", ("postgres", "--version"), ("/docker-entrypoint-initdb.d",)),
        (
            "python",
            "ok",
            (
                "python",
                "-c",
                "import http.server; http.server.HTTPServer.serve_forever=lambda s:print('ok'); import app.__main__",
            ),
            ("/app",),
        ),
        (
            "node",
            "ok",
            ("node", "-e", "require('fs').accessSync('src/server.js');console.log('ok')"),
            ("/app",),
        ),
    ]:
        suite = "services" if name in ("redis", "postgres", "nginx") else "web"
        yield Case("public-" + name, suite, "examples/public/" + name, output, args, paths)
    for name in ("rust", "cpp", "java", "dotnet", "python", "php", "ruby", "bun"):
        suite = (
            "compiled"
            if name in ("rust", "cpp")
            else "managed"
            if name in ("java", "dotnet")
            else "scripts"
        )
        yield Case(name, suite, "compat/cases/" + name, "total=42")

    for name, recipe in {
        "optional-glob": """FROM scratch AS release
COPY input/a /bin/grafana
FROM scratch
COPY --from=release /bin/grafana* /bin/*/grafana* /bin/""",
        "config": """FROM scratch
ARG PREFIX=/srv
ENV HOME=${PREFIX}/app WORD="hello world"
ENV LEGACY first \tsecond
WORKDIR $HOME
COPY input/a ./
LABEL example="two words"
USER 123:456
EXPOSE 8080/tcp 8125/udp
STOPSIGNAL SIGINT
ENTRYPOINT ["/srv/app/a"]
CMD ["--help"]""",
        "ignore": "FROM scratch\nCOPY input/ /payload/",
        "json-space": 'FROM scratch\nCOPY ["input/a", "/dir with spaces/a file"]',
        "heredoc": "FROM scratch\nCOPY <<EOF /config\nline one\nline two\nEOF",
        "stages": """FROM scratch AS first
COPY input/a /source
FROM scratch AS second
COPY input/b.txt /second
FROM scratch
COPY --from=first --chown=12:13 --chmod=0400 /source /bin/tool
COPY --from=second /second /etc/data""",
        "archive": "FROM scratch\nADD bundle.tar /data/",
        "symlink": "FROM scratch\nCOPY input/ /app/",
        "health": """FROM scratch
COPY input/a /probe
HEALTHCHECK --interval=10s --timeout=2s --retries=2 CMD ["/probe"]
CMD ["/probe"]""",
    }.items():
        yield Case(name, "core", dockerfile=recipe + "\n")

    for name, fixture, recipe, expected in synthetic.CASES:
        yield Case(name, "dockerfile", expected=expected, dockerfile=recipe + "\n", fixture=fixture)

    # Each dimension changes an instruction or the resulting filesystem.
    sources = {
        "file": "COPY {flags}input/a {dest}",
        "tree": "COPY {flags}input/ {dest}",
        "glob": "COPY {flags}input/*.txt {dest}",
        "stage": "COPY {flags}--from=src /data/ {dest}",
        "link": "COPY {flags}--link input/ {dest}",
    }
    destinations = ["/out/", "relative/", "/a/b/c/", "/data-v1/", "./nested/dir/"]
    for (kind, template), (index, dest), mode, owner in product(
        sources.items(),
        enumerate(destinations),
        ("", "0444", "0755", "0640", "0700"),
        ("", "1000", "42:17", "0:5"),
    ):
        flags = (f"--chmod={mode} " if mode else "") + (f"--chown={owner} " if owner else "")
        prefix = "FROM scratch AS src\nCOPY input/ /data/\n" if kind == "stage" else ""
        workdir = "WORKDIR /work\n" if not dest.startswith("/") else ""
        recipe = prefix + "FROM scratch\n" + workdir + template.format(flags=flags, dest=dest)
        name = f"copy-{kind}-{index}-{mode or 'default'}-{owner.replace(':', '_') or 'default'}"
        yield Case(name, "copy", dockerfile=recipe + "\n")


def materialize(case, path, platform=None):
    if case.suite in ("official", "projects"):
        return prepare(case.name, path, platform)
    if case.name == "public-nginx":
        # nginx -t binds its listener. Use the same unprivileged port on
        # rootless workers and inside the disposable pod.
        context = shutil.copytree(ROOT / case.context, path / "nginx")
        config = context / "nginx.conf"
        config.write_text(config.read_text().replace("listen 80;", "listen 18080;"))
        return context
    if case.context:
        return ROOT / case.context
    if case.suite == "dockerfile":
        return synthetic.populate(case, path)
    (path / "input/sub").mkdir(parents=True)
    for name in ("a", "b.txt", "c.txt", "sub/file"):
        file = path / "input" / name
        file.write_text(name + "\n")
        file.chmod(0o644)
    if case.name == "ignore":
        (path / ".dockerignore").write_text("input/*.txt\n!input/c.txt\ninput/sub/\n")
    if case.name == "symlink":
        (path / "input/alias").symlink_to("sub/file")
    if case.name == "archive":
        import tarfile

        with tarfile.open(path / "bundle.tar", "w") as archive:
            archive.add(path / "input", arcname="payload")
    (path / "Dockerfile").write_text(case.dockerfile)
    return path
