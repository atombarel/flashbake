"""Small Dockerfiles that each target one feature or one filesystem edge case.

Every case builds with BuildKit and Flashbake, then compares the image
configuration and every file of the exported filesystem: type, owner, mode,
link target and content. A case with `expected` also runs the image.

Cases build without network. `RUN` cases start from Alpine and use BusyBox.
Keep each case focused, so a failure names the feature that differs.
"""

import bz2
import gzip
import io
import lzma
import os
import tarfile

ALPINE = "alpine:3.22"


def _context(path):
    """The default context: a few files with fixed modes."""
    (path / "input/sub").mkdir(parents=True)
    for name in ("a", "b.txt", "c.txt", "sub/file"):
        file = path / "input" / name
        file.write_text(name + "\n")
        file.chmod(0o644)


def _tar(files, compress=None):
    """A tar archive of (name, kind, data/target, mode) entries."""
    raw = io.BytesIO()
    with tarfile.open(fileobj=raw, mode="w", format=tarfile.PAX_FORMAT) as archive:
        for name, kind, value, mode in files:
            info = tarfile.TarInfo(name)
            info.mode = mode
            info.uid, info.gid = 1000, 1000
            info.mtime = 1_700_000_000
            if kind == "dir":
                info.type = tarfile.DIRTYPE
                archive.addfile(info)
            elif kind == "symlink":
                info.type, info.linkname = tarfile.SYMTYPE, value
                archive.addfile(info)
            elif kind == "hardlink":
                info.type, info.linkname = tarfile.LNKTYPE, value
                archive.addfile(info)
            else:
                info.size = len(value)
                archive.addfile(info, io.BytesIO(value))
    data = raw.getvalue()
    if compress == "gz":
        return gzip.compress(data, mtime=0)
    if compress == "bz2":
        return bz2.compress(data)
    if compress == "xz":
        return lzma.compress(data)
    return data


ARCHIVE = [
    ("pkg", "dir", None, 0o755),
    ("pkg/bin", "dir", None, 0o750),
    ("pkg/bin/tool", "file", b"#!/bin/sh\necho tool\n", 0o755),
    ("pkg/etc/conf", "file", b"key=value\n", 0o600),
    ("pkg/link", "symlink", "bin/tool", 0o777),
    ("pkg/hard", "hardlink", "pkg/bin/tool", 0o755),
    ("pkg/setuid", "file", b"suid\n", 0o4755),
]


def _fixture_names(path):
    root = path / "input"
    (root / "dir with spaces").mkdir()
    (root / "dir with spaces/file name.txt").write_text("spaces\n")
    (root / "caf\u00e9-\u00fcber-\u65e5\u672c.txt").write_text("unicode\n")
    long = root / ("d" * 60) / ("e" * 60)
    long.mkdir(parents=True)
    (long / ("f" * 120)).write_text("long name\n")
    deep = root.joinpath(*[f"level{i}" for i in range(24)])
    deep.mkdir(parents=True)
    (deep / "leaf").write_text("deep\n")
    (root / "empty-dir").mkdir()
    (root / "-dash").write_text("dash\n")
    (root / "#hash").write_text("hash\n")


def _fixture_modes(path):
    root = path / "input"
    for name, mode in [
        ("exec", 0o755),
        ("private", 0o600),
        ("readonly", 0o444),
        ("group", 0o2755),
        ("odd", 0o751),
    ]:
        (root / name).write_text(name + "\n")
        (root / name).chmod(mode)
    (root / "sticky").mkdir()
    (root / "sticky").chmod(0o1777)
    (root / "closed").mkdir()
    (root / "closed/inside").write_text("inside\n")
    (root / "closed").chmod(0o700)


def _fixture_links(path):
    root = path / "input"
    (root / "rel").symlink_to("sub/file")
    (root / "abs").symlink_to("/etc/hostname")
    (root / "dangling").symlink_to("missing/target")
    (root / "dirlink").symlink_to("sub")
    (root / "up").symlink_to("../outside-of-input")
    os.link(root / "a", root / "a-hardlink")
    os.link(root / "a", root / "sub/a-hardlink")


def _fixture_ignore(path):
    root = path / "input"
    (root / "logs/nested").mkdir(parents=True)
    for name in ("logs/app.log", "logs/nested/deep.log", "logs/keep.log", "logs/readme"):
        (root / name).write_text(name + "\n")
    (root / "node_modules/pkg").mkdir(parents=True)
    (root / "node_modules/pkg/index.js").write_text("module\n")
    (root / ".env").write_text("SECRET=1\n")
    (root / ".git").mkdir()
    (root / ".git/HEAD").write_text("ref: refs/heads/main\n")
    (path / ".dockerignore").write_text(
        "# comments and blank lines are ignored\n\n"
        "**/*.log\n"
        "!input/logs/keep.log\n"
        "input/node_modules\n"
        "input/.env\n"
        "input/.git/\n"
        "input/sub/../b.txt\n"
        "Dockerfile\n"
        ".dockerignore\n"
    )


def _fixture_large(path):
    root = path / "input"
    # Deterministic, incompressible-looking content.
    state = 0x2545F4914F6CDD1D
    chunk = bytearray()
    for _ in range(1 << 16):
        state ^= (state << 13) & 0xFFFFFFFFFFFFFFFF
        state ^= state >> 7
        state ^= (state << 17) & 0xFFFFFFFFFFFFFFFF
        chunk += state.to_bytes(8, "little")
    (root / "big.bin").write_bytes(bytes(chunk) * 20)  # 10 MiB
    (root / "zero.bin").write_bytes(bytes(3 << 20))
    (root / "empty").write_bytes(b"")
    many = root / "many"
    many.mkdir()
    for i in range(2000):
        (many / f"f{i:04}").write_text(f"{i}\n")


def _fixture_archives(path):
    (path / "plain.tar").write_bytes(_tar(ARCHIVE))
    (path / "pkg.tar.gz").write_bytes(_tar(ARCHIVE, "gz"))
    (path / "pkg.tar.bz2").write_bytes(_tar(ARCHIVE, "bz2"))
    (path / "pkg.tar.xz").write_bytes(_tar(ARCHIVE, "xz"))
    (path / "not-an-archive.gz").write_bytes(b"plain text with a .gz name\n")
    (path / "data.txt").write_text("not extracted\n")


def _fixture_dotfiles(path):
    root = path / "input"
    (root / ".hidden").write_text("hidden\n")
    (root / ".config").mkdir()
    (root / ".config/app.conf").write_text("conf\n")
    (root / "..double").write_text("double\n")
    (root / "visible").write_text("visible\n")


# Entries an archive may carry that a clean tree never has: a "./" prefix,
# an absolute name, parents without entries, a duplicate (the last one wins),
# a restrictive directory and a PAX long name.
TRICKY = [
    ("./dot/file", "file", b"dot\n", 0o644),
    ("/abs/file", "file", b"absolute\n", 0o644),
    ("implied/deep/file", "file", b"implied\n", 0o640),
    ("dup", "file", b"first\n", 0o644),
    ("dup", "file", b"second\n", 0o600),
    ("private", "dir", None, 0o700),
    ("private/inside", "file", b"inside\n", 0o644),
    ("shared", "dir", None, 0o2775),
    ("empty", "file", b"", 0o640),
    ("long/" + "n" * 150, "file", b"long\n", 0o644),
    ("link-to-private", "symlink", "private/inside", 0o777),
]


def _fixture_tricky(path):
    (path / "tricky.tar").write_bytes(_tar(TRICKY))
    (path / "tricky.tgz").write_bytes(_tar(TRICKY, "gz"))


FIXTURES = {
    "names": _fixture_names,
    "modes": _fixture_modes,
    "links": _fixture_links,
    "ignore": _fixture_ignore,
    "large": _fixture_large,
    "archives": _fixture_archives,
    "dotfiles": _fixture_dotfiles,
    "tricky": _fixture_tricky,
}


# (name, fixture, recipe, expected output when the image runs)
CASES = [
    # --- Parsing and variables -------------------------------------------
    (
        "arg-scopes",
        "",
        """ARG BASE=scratch
ARG GLOBAL=global
FROM ${BASE}
ARG GLOBAL
ARG LOCAL=local
ARG EMPTY
ENV FROM_GLOBAL=${GLOBAL} FROM_LOCAL=$LOCAL FROM_EMPTY="${EMPTY}"
LABEL global=${GLOBAL} local=${LOCAL}
COPY input/a /${GLOBAL}/${LOCAL}/a""",
        "",
    ),
    (
        "variable-modifiers",
        "",
        """FROM scratch
ARG SET=value
ARG UNSET
ENV DEFAULT=${UNSET:-fallback} ALT=${SET:+alternate} NOALT=${UNSET:+alternate} \\
    KEEP=${SET:-ignored} ESCAPED=\\$SET BRACED=${SET}suffix QUOTED='$SET' DOUBLE="$SET"
ENV CHAIN=$DEFAULT-$ALT
WORKDIR /srv/${SET}
LABEL "key with space"="${SET} and ${DEFAULT}" multi.line="a \\
b"
COPY input/a ${UNSET:-copied}/""",
        "",
    ),
    (
        "escape-directive",
        "",
        """# escape=`
FROM scratch
ENV PATHS=C:\\tools\\bin `
    NEXT=line
LABEL note="a `
continued value"
COPY input/a /escaped/""",
        "",
    ),
    (
        "continuations-and-comments",
        "",
        """FROM scratch

# A comment before an instruction
ENV A=1 \\
# a comment inside a continuation
    B=2 \\

    C=3
COPY \\
    input/a \\
    input/b.txt \\
    /dest/
  LABEL indented=yes""",
        "",
    ),
    (
        "workdir-chain",
        "",
        """FROM scratch
WORKDIR /a
WORKDIR b
WORKDIR ../c/./d
COPY input/a .
WORKDIR /
COPY input/b.txt relative/""",
        "",
    ),
    (
        "command-forms",
        "",
        """FROM scratch AS shell
SHELL ["/bin/bash", "-o", "pipefail", "-c"]
CMD echo $HOME | cat
FROM scratch AS entry
ENTRYPOINT ["/bin/app", "--flag"]
CMD ["default"]
FROM entry
ENTRYPOINT /bin/other run
STOPSIGNAL 9
COPY input/a /""",
        "",
    ),
    (
        "config-fields",
        "",
        """FROM scratch
USER nobody
USER 1000:1000
VOLUME /data /logs
VOLUME ["/cache dir"]
EXPOSE 80 443/tcp 53/udp 9000-9002 8125/sctp
LABEL org.opencontainers.image.title=compat a=1 b="two words" a=override
HEALTHCHECK --interval=5s --timeout=3s --start-period=30s --start-interval=1s --retries=4 \\
    CMD curl -f http://localhost/ || exit 1
STOPSIGNAL SIGUSR1
MAINTAINER compat <compat@example.invalid>
COPY input/a /""",
        "",
    ),
    (
        "healthcheck-none",
        "",
        """FROM scratch AS parent
HEALTHCHECK CMD ["/probe"]
COPY input/a /
FROM parent
HEALTHCHECK NONE""",
        "",
    ),
    (
        "onbuild-recorded",
        "",
        """FROM scratch
ONBUILD COPY input/a /triggered
ONBUILD RUN echo later
COPY input/a /""",
        "",
    ),
    # --- COPY and ADD from the context ------------------------------------
    (
        "copy-sources",
        "",
        """FROM scratch
COPY input/a input/b.txt /many/
COPY input/*.txt /glob/
COPY input/[ab]* /class/
COPY input/?.txt /single/
COPY input/sub /contents-only
COPY input/sub/ /trailing/
COPY input/a /renamed
COPY input/a /dir/
COPY ["input/sub/file", "/json form/"]""",
        "",
    ),
    (
        "copy-ownership",
        "",
        """FROM scratch
COPY --chown=1000 input/a /uid-only
COPY --chown=1000:2000 input/a /uid-gid
COPY --chown=0:0 --chmod=0700 input/ /tree/
COPY --chmod=0750 input/sub /dirmode/
COPY --link --chown=33:33 --chmod=0640 input/ /linked/""",
        "",
    ),
    ("copy-names", "names", "FROM scratch\nCOPY input/ /names/", ""),
    ("copy-modes", "modes", "FROM scratch\nCOPY input/ /modes/", ""),
    (
        "copy-symlinks",
        "links",
        """FROM scratch
COPY input/ /tree/
COPY input/rel /followed-file
COPY input/dirlink /followed-dir/""",
        "",
    ),
    ("copy-hardlinks", "links", "FROM scratch\nCOPY input/ /one/\nCOPY input/ /two/", ""),
    ("dockerignore-patterns", "ignore", "FROM scratch\nCOPY . /context/", ""),
    ("copy-large", "large", "FROM scratch\nCOPY input/ /data/", ""),
    (
        "add-archives",
        "archives",
        """FROM scratch
ADD plain.tar /plain/
ADD pkg.tar.gz /gz/
ADD pkg.tar.bz2 /bz2/
ADD pkg.tar.xz pkg.tar.gz /both/
ADD pkg.tar.gz /no-slash
ADD not-an-archive.gz /copied/
ADD --chmod=0600 data.txt /added
ADD --chown=7:8 plain.tar /owned/""",
        "",
    ),
    (
        "heredoc-copy",
        "",
        """FROM scratch
ARG NAME=world
COPY <<EOF /expanded
hello ${NAME}
EOF
COPY <<"EOF" /literal
hello ${NAME}
EOF
COPY <<one <<two /pair/
first
one
second
two
COPY --chmod=0755 <<-EOF /tabs
	stripped tab
	EOF""",
        "",
    ),
    # --- Multi-stage ------------------------------------------------------
    (
        "stage-references",
        "",
        """FROM scratch AS base
COPY input/a /base
FROM base AS child
COPY input/b.txt /child
FROM scratch AS unused
COPY input/c.txt /never
FROM scratch
COPY --from=0 /base /by-index
COPY --from=child / /from-child/
COPY --from=base --chown=5:6 /base /owned""",
        "",
    ),
    (
        "copy-from-image",
        "",
        """FROM scratch
COPY --from=@ALPINE@ /etc/os-release /etc/alpine-release /from-image/
COPY --from=@ALPINE@ /bin/busybox /bin/
COPY --from=@ALPINE@ /etc/apk/ /apk/""",
        "",
    ),
    # --- RUN: layers and filesystem changes -------------------------------
    (
        "run-whiteouts",
        "",
        """FROM @ALPINE@
RUN mkdir -p /w/keep /w/gone/deep && touch /w/keep/a /w/gone/deep/b /w/file /w/other
RUN rm -rf /w/gone /w/file && rm /etc/motd
RUN rm -rf /usr/share/apk && rm /bin/ping 2>/dev/null; true""",
        "",
    ),
    (
        "run-opaque-directory",
        "",
        """FROM @ALPINE@
RUN mkdir -p /o/sub && touch /o/old /o/sub/old
RUN rm -rf /o && mkdir -p /o/sub && touch /o/new /o/sub/new
RUN rm -rf /etc/apk/keys && mkdir /etc/apk/keys && echo replaced > /etc/apk/keys/only""",
        "",
    ),
    (
        "run-type-changes",
        "",
        """FROM @ALPINE@
RUN mkdir /t && mkdir /t/dir-to-file /t/dir-to-link && touch /t/file-to-dir /t/file-to-link \\
    && ln -s /etc /t/link-to-dir && ln -s /etc/hostname /t/link-to-file
RUN rm -rf /t/dir-to-file && echo now a file > /t/dir-to-file \\
    && rm /t/file-to-dir && mkdir /t/file-to-dir && touch /t/file-to-dir/inside \\
    && rm -rf /t/dir-to-link && ln -s /usr /t/dir-to-link \\
    && rm /t/file-to-link && ln -s ../etc/passwd /t/file-to-link \\
    && rm /t/link-to-dir && mkdir /t/link-to-dir \\
    && rm /t/link-to-file && echo file > /t/link-to-file""",
        "",
    ),
    (
        "run-metadata-only",
        "",
        """FROM @ALPINE@
RUN chmod 0700 /home && chown 1:2 /srv && chmod 4755 /bin/busybox && chmod 0600 /etc/shells
RUN chown -h 3:4 /bin/sh""",
        "",
    ),
    (
        "run-copy-up",
        "",
        """FROM @ALPINE@
RUN echo extra >> /etc/profile && sed -i 's/root/ROOT/' /etc/group
RUN printf 'line\\n' >> /etc/profile""",
        "",
    ),
    (
        "run-hardlinks",
        "",
        """FROM @ALPINE@
RUN mkdir /h && echo data > /h/a && ln /h/a /h/b && ln /h/a /h/c && echo changed >> /h/c
RUN rm /h/b && mkdir /h2 && echo two > /h2/x && ln /h2/x /h2/y""",
        "",
    ),
    (
        "run-special-files",
        "",
        """FROM @ALPINE@
RUN mkdir /s && mkfifo /s/fifo && chmod 0600 /s/fifo \\
    && mkdir -m 1777 /s/sticky && mkdir -m 2775 /s/setgid \\
    && touch /s/setuid && chmod 4750 /s/setuid \\
    && ln -s /proc/self/fd /s/fd-link && ln -s . /s/loop && ln -s /s/missing /s/dangling""",
        "",
    ),
    (
        "run-many-files",
        "",
        """FROM @ALPINE@
RUN mkdir /m && cd /m && i=0 && while [ $i -lt 3000 ]; do \\
      mkdir -p d$((i % 30)) && echo $i > d$((i % 30))/f$i; i=$((i + 1)); done
RUN cd /m && rm -rf d1 d2 && find . -name 'f1*' -delete""",
        "",
    ),
    (
        "run-runtime-files",
        "",
        """FROM @ALPINE@
RUN echo 10.0.0.1 extra >> /etc/hosts; echo nameserver 10.0.0.1 >> /etc/resolv.conf; \\
    echo changed > /etc/hostname; touch /tmp/kept /var/tmp/kept /run/kept /dev/shm/gone 2>/dev/null; true
RUN test -f /tmp/kept && test -f /run/kept""",
        "",
    ),
    # --- RUN: execution environment --------------------------------------
    (
        "run-environment",
        "",
        """FROM @ALPINE@
ARG BUILD_ONLY=arg-value
ENV PERSISTED=env-value PATH=/opt/bin:$PATH
WORKDIR /work/dir
RUN mkdir -p /opt/bin && printf '#!/bin/sh\\necho from-path\\n' > /opt/bin/tool && chmod +x /opt/bin/tool
RUN { echo "arg=$BUILD_ONLY env=$PERSISTED pwd=$(pwd) user=$(id -u):$(id -g)"; tool; \\
      echo "home=$HOME"; echo "path=$PATH"; } > /out
RUN ["/bin/sh", "-c", "echo exec form $PERSISTED > /exec-form"]
CMD ["cat", "/out", "/exec-form"]""",
        "arg=arg-value env=env-value pwd=/work/dir user=0:0",
    ),
    (
        "run-platform-args",
        "",
        """FROM @ALPINE@
ARG TARGETPLATFORM
ARG TARGETOS
ARG TARGETARCH
ARG BUILDPLATFORM
RUN echo "$TARGETPLATFORM $TARGETOS $TARGETARCH $BUILDPLATFORM" > /platform
CMD ["cat", "/platform"]""",
        "linux",
    ),
    (
        "run-user",
        "",
        """FROM @ALPINE@
RUN addgroup -g 4242 app && adduser -D -u 4242 -G app -h /home/app app
USER app
RUN touch /home/app/owned && mkdir /home/app/dir && id > /home/app/id
WORKDIR /home/app/created-by-workdir
USER 4243:4244
WORKDIR /numeric
USER root
COPY --chown=app:app input/a /home/app/named
COPY --chown=nobody input/b.txt /nobody
CMD ["cat", "/home/app/id"]""",
        "uid=4242(app) gid=4242(app)",
    ),
    (
        "run-shell",
        "",
        """FROM @ALPINE@
SHELL ["/bin/sh", "-e", "-u", "-c"]
RUN echo "shell=$0" > /shell
SHELL ["/bin/busybox", "ash", "-c"]
RUN echo second > /second
CMD cat /shell /second""",
        "second",
    ),
    (
        "run-heredoc",
        "",
        """FROM @ALPINE@
ARG WHO=heredoc
RUN <<EOF
set -e
mkdir /hd
echo "first ${WHO}" > /hd/one
echo second >> /hd/one
EOF
RUN <<EOF sh
echo "piped to sh" > /hd/two
EOF
RUN <<'EOF'
echo '${WHO} stays literal' > /hd/three
EOF
RUN cat <<A > /hd/four && cat <<B >> /hd/four
from a
A
from b
B
CMD ["cat", "/hd/one", "/hd/two", "/hd/three", "/hd/four"]""",
        "first heredoc",
    ),
    (
        "run-symlinked-paths",
        "",
        """FROM @ALPINE@
RUN mkdir -p /real/dir && ln -s /real /abs-link && ln -s real /rel-link && ln -s /real/dir /deep-link
COPY input/a /abs-link/dir/through-abs
COPY input/b.txt /rel-link/through-rel
COPY input/ /deep-link/tree/
WORKDIR /abs-link/work
RUN touch created-in-workdir && pwd > /pwd
COPY input/c.txt ./via-workdir""",
        "",
    ),
    # --- RUN --mount ------------------------------------------------------
    (
        "mount-cache",
        "",
        """FROM @ALPINE@
RUN --mount=type=cache,target=/cache,id=compat-shared,sharing=locked \\
    echo one > /cache/value && ls -la /cache > /dev/null
RUN --mount=type=cache,target=/cache,id=compat-shared \\
    cat /cache/value > /seen
RUN --mount=type=cache,target=/owned,uid=1000,gid=1000,mode=0750 \\
    stat -L -c '%u:%g:%a' /owned > /owned-stat
RUN --mount=type=cache,target=/etc/apk/cache touch /etc/apk/cache/not-in-image
CMD ["cat", "/seen", "/owned-stat"]""",
        "1000:1000:750",
    ),
    (
        "mount-bind-and-tmpfs",
        "",
        """FROM @ALPINE@ AS tools
RUN mkdir /tools && echo tool > /tools/t
FROM @ALPINE@
RUN --mount=type=bind,source=input,target=/ctx cat /ctx/a /ctx/sub/file > /from-context
RUN --mount=type=bind,source=input,target=/ctx,rw touch /ctx/discarded && cp /ctx/b.txt /copied
RUN --mount=type=bind,from=tools,source=/tools,target=/mnt/tools cat /mnt/tools/t > /from-stage
RUN --mount=type=tmpfs,target=/scratch echo temp > /scratch/x && test -f /scratch/x
RUN --mount=type=tmpfs,target=/var/log echo hidden > /var/log/new && touch /visible
RUN --mount=type=secret,id=absent,required=false test ! -e /run/secrets/absent && touch /no-secret
RUN --mount=type=bind,source=input/a,target=/single,ro cat /single > /single-file
CMD ["cat", "/from-context", "/from-stage"]""",
        "tool",
    ),
    (
        "run-network-none",
        "",
        """FROM @ALPINE@
RUN --network=none sh -c '! wget -q -T 2 -O /dev/null http://example.invalid' && echo offline > /offline
RUN --network=none sh -c '! nc -w 2 1.1.1.1 53 </dev/null' && echo no-route >> /offline
CMD ["cat", "/offline"]""",
        "no-route",
    ),
    # --- Multi-stage with RUN ---------------------------------------------
    (
        "stages-with-run",
        "",
        """FROM @ALPINE@ AS build
RUN mkdir -p /out/bin /out/lib && echo '#!/bin/sh' > /out/bin/app && chmod 0755 /out/bin/app \\
    && ln -s ../lib/libx.so.1 /out/bin/libx && echo lib > /out/lib/libx.so.1 \\
    && ln /out/lib/libx.so.1 /out/lib/libx.so && chown -R 10:20 /out && chmod 4711 /out/bin/app
FROM build AS test
RUN test -u /out/bin/app && test -L /out/bin/libx
FROM @ALPINE@
COPY --from=build /out/ /usr/local/
COPY --from=build --chown=0:0 /out/bin/app /root-owned
COPY --from=build --link /out/lib /linked-lib
RUN stat -c '%n %u:%g %a %h' /usr/local/bin/* /usr/local/lib/* > /listing
CMD ["cat", "/listing"]""",
        "/usr/local/bin/app 10:20 4711",
    ),
    (
        "stages-onbuild",
        "",
        """FROM @ALPINE@ AS parent
ONBUILD RUN echo triggered > /onbuild
ONBUILD COPY input/a /onbuild-copy
FROM parent AS child
RUN echo child > /child
FROM child
RUN cat /child > /final""",
        "",
    ),
    # --- More parsing and image configuration ------------------------------
    (
        "instruction-case",
        "",
        """from scratch as Base
copy input/a /a
From base AS second
Label lower=yes
coPY --from=base /a /from-upper
eNv mixed=case""",
        "",
    ),
    (
        "env-forms",
        "",
        """FROM scratch
ENV LEGACY value with  spaces
ENV EMPTY= QUOTED="a \\"quoted\\" word" SINGLE='single $NOEXPAND'
ENV X=1
ENV X=2 Y=$X
ENV Z=${X}${Y}
LABEL y=$Y z=$Z
COPY input/a /$Z/""",
        "",
    ),
    (
        "label-quoting",
        "",
        """FROM scratch
LABEL "quoted key"="v" 'single'='s q' escaped="a\\"b" unicode="caf\u00e9 \u2615" empty="" \\
    literal="line1\\nline2"
LABEL com.example.version=1.0 com.example.list="a,b,c"
COPY input/a /""",
        "",
    ),
    (
        "inherited-config",
        "",
        """FROM scratch AS parent
ENV P=parent SHARED=parent
LABEL parent=yes shared=parent
WORKDIR /parent/dir
USER 1:1
EXPOSE 80
VOLUME /pvol
STOPSIGNAL SIGINT
CMD ["parent-cmd"]
COPY input/a /
FROM parent
ENV SHARED=child
LABEL shared=child
EXPOSE 81
ENTRYPOINT ["/child"]""",
        "",
    ),
    (
        "cmd-shell-fallback",
        "",
        """FROM scratch
CMD [not, json]
ENTRYPOINT ["unterminated"
COPY input/a /""",
        "",
    ),
    (
        "healthcheck-forms",
        "",
        """FROM scratch AS exec
HEALTHCHECK --interval=1m30s --retries=0 CMD ["/bin/check", "arg"]
COPY input/a /
FROM exec
HEALTHCHECK --timeout=10ms CMD /bin/check shell""",
        "",
    ),
    (
        "args-in-instructions",
        "",
        """ARG BASE=scratch
FROM $BASE
ARG UID=1234
ARG GID=5678
ARG MODE=0640
ARG DEST=/dest
ARG PORT=8080
ARG SIG=SIGTERM
COPY --chown=${UID}:${GID} --chmod=${MODE} input/a ${DEST}/
EXPOSE ${PORT}/tcp 80 80/tcp 53/udp 53/udp
STOPSIGNAL $SIG
USER ${UID}:${GID}
WORKDIR ${DEST}/work
LABEL port=$PORT""",
        "",
    ),
    (
        "stage-arg-inheritance",
        "",
        """FROM @ALPINE@ AS base
ARG FROM_PARENT=parent
ENV SHADOWED=env
ARG SHADOWED=arg
FROM base
RUN echo "parent=${FROM_PARENT:-none} shadowed=$SHADOWED" > /inherited
CMD ["cat", "/inherited"]""",
        "",
    ),
    (
        "stage-from-arg",
        "",
        """ARG STAGE=two
FROM scratch AS one
COPY input/a /one
FROM scratch AS two
COPY input/b.txt /two
FROM ${STAGE}
COPY input/c.txt /final""",
        "",
    ),
    (
        "arg-env-precedence",
        "",
        """ARG IMAGE=@ALPINE@
FROM ${IMAGE} AS base
ARG X=arg
ENV X=env
ARG X=arg-again
RUN echo "x=$X" > /x
ARG LATE
ENV FROM_LATE=${LATE:-unset}
FROM base
ARG X=child-arg
RUN echo "child x=$X late=$FROM_LATE" >> /x
CMD ["cat", "/x"]""",
        "child x=child-arg late=unset",
    ),
    # --- More COPY and ADD -------------------------------------------------
    (
        "copy-onto-existing",
        "",
        """FROM @ALPINE@
COPY input/a /etc/hostname
COPY input/ /etc/
COPY input/sub/ /usr/bin/
COPY input/a /var/run/through-symlink
COPY --chmod=0600 input/b.txt /etc/b.txt
COPY --chown=9:9 input/sub /etc/sub""",
        "",
    ),
    (
        "copy-exclude",
        "",
        """FROM scratch
COPY --exclude=*.txt input/ /no-txt/
COPY --exclude=sub --exclude=a input/ /only-txt/
COPY --exclude=**/file input/ /no-file/""",
        "",
    ),
    (
        "copy-parents",
        "",
        """FROM scratch
COPY --parents input/sub/file input/a /p/
COPY --parents input/*.txt /globbed/
COPY --parents ./input/./sub/file /pivot/""",
        "",
    ),
    (
        "copy-glob-directories",
        "",
        """FROM scratch
COPY input/s* /globdir/
COPY input/*/file /nested-glob/
COPY input/** /doublestar/""",
        "",
    ),
    (
        "copy-dotfiles",
        "dotfiles",
        """FROM scratch
COPY input/ /all/
COPY input/.* /dots/
COPY input/.config /config-contents/""",
        "",
    ),
    (
        "add-local",
        "archives",
        """FROM scratch
ADD input/sub /added-dir/
ADD input/a input/b.txt /added-many/
ADD --chown=3:4 input/ /added-owned/
ADD plain.tar /merge/
ADD pkg.tar.gz /merge/""",
        "",
    ),
    (
        "add-archive-entries",
        "tricky",
        """FROM scratch
ADD tricky.tar /plain/
ADD tricky.tgz /gzip/
ADD --chown=1:2 tricky.tar /owned/""",
        "",
    ),
    # --- More RUN ------------------------------------------------------------
    (
        "run-identity",
        "",
        """FROM @ALPINE@
RUN { umask; hostname; id; echo "home=$HOME"; echo "path=$PATH"; pwd; } > /identity
CMD ["cat", "/identity"]""",
        "uid=0(root) gid=0(root) groups=0(root),1(bin),2(daemon),3(sys),4(adm),6(disk),10(wheel)",
    ),
    (
        "run-environment-listing",
        "",
        """FROM @ALPINE@
ENV CUSTOM=value
ARG BUILDARG=build
RUN env | grep -v -e '^SHLVL=' -e '^_=' -e '^PWD=' -e '^OLDPWD=' -e '^OTEL_' -e '^TRACEPARENT=' \\
    | sort > /env
CMD ["cat", "/env"]""",
        "BUILDARG=build",
    ),
    (
        "run-user-groups",
        "",
        """FROM @ALPINE@
RUN addgroup -g 6000 extra && addgroup -g 6001 other && adduser -D -u 5000 member \\
    && addgroup member extra && addgroup member other
USER member
RUN id > /home/member/groups
USER member:extra
RUN id >> /home/member/groups
USER 5000
RUN id >> /home/member/groups
USER 12345
RUN id > /tmp/numeric
USER 12345:6001
RUN id >> /tmp/numeric
USER root
CMD ["cat", "/home/member/groups", "/tmp/numeric"]""",
        "uid=5000(member) gid=5000(member)",
    ),
    (
        "run-stdin",
        "",
        """FROM @ALPINE@
RUN cat > /stdin-content; wc -c < /stdin-content > /stdin-size
RUN test ! -t 0 && test ! -t 1 && echo not-a-tty > /tty
CMD ["cat", "/stdin-size", "/tty"]""",
        "not-a-tty",
    ),
    (
        "run-dev-nodes",
        "",
        """FROM @ALPINE@
RUN for d in null zero full random urandom tty; do test -c /dev/$d; done \\
    && test -d /dev/shm && test -d /dev/pts && test -w /dev/null \\
    && head -c 4 /dev/zero | od -An -tx1 > /zeros && echo ok > /dev-ok
CMD ["cat", "/dev-ok"]""",
        "ok",
    ),
    (
        "setgid-parent-propagation",
        "",
        """FROM @ALPINE@
RUN chown 7:7 /opt && chmod 2750 /opt
COPY input/a /opt/copied/a
COPY --chown=1:2 input/b.txt /opt/chowned/deep/
ADD input/sub /opt/added/
WORKDIR /opt/work/dir
RUN touch /opt/copied/b /opt/work/dir/c && mkdir /opt/run-made && touch /opt/run-made/d
USER 1000:1000
WORKDIR /opt/user-work""",
        "",
    ),
    (
        "run-rename",
        "",
        """FROM @ALPINE@
RUN mkdir -p /r/dir/sub && echo x > /r/dir/sub/f && echo y > /r/file
RUN mv /r/dir /r/moved && mv /r/file /r/moved/file && mv /etc/motd /etc/motd.old \\
    && mv /etc/apk /etc/apk-renamed""",
        "",
    ),
    (
        "run-replace-base-entries",
        "",
        """FROM @ALPINE@
RUN rm -rf /media && ln -s /mnt /media && rm -rf /srv && echo file > /srv \\
    && rm /etc/issue && mkdir /etc/issue && touch /etc/issue/inside \\
    && rm /bin/ls && ln -s /bin/true /bin/ls""",
        "",
    ),
    (
        "run-recreate-cycle",
        "",
        """FROM @ALPINE@
RUN echo 1 > /cycle && mkdir /cycledir && touch /cycledir/a
RUN rm -rf /cycle /cycledir
RUN echo 3 > /cycle && mkdir /cycledir && touch /cycledir/b
RUN rm /cycledir/b && touch /cycledir/c
RUN rm -rf /cycledir && ln -s /cycle /cycledir""",
        "",
    ),
    (
        "run-sparse-and-large",
        "",
        """FROM @ALPINE@
RUN truncate -s 64M /sparse && printf tail >> /sparse \\
    && yes abcdefgh | head -c 20000000 > /large && : > /empty""",
        "",
    ),
    (
        "run-directory-metadata",
        "",
        """FROM @ALPINE@
RUN chmod 0711 /var/cache && chown 7:7 /opt && chmod g+s /opt \\
    && mkdir -p /usr/share/brand/new/deep && touch /usr/share/brand/new/deep/f
RUN chmod 0700 /usr/share/brand
WORKDIR /opt/inherits/setgid
RUN touch created""",
        "",
    ),
    (
        "run-on-scratch",
        "",
        """FROM @ALPINE@ AS tools
FROM scratch
COPY --from=tools /lib/ /lib/
COPY --from=tools /bin/busybox /bin/busybox
RUN ["/bin/busybox", "sh", "-c", "/bin/busybox mkdir -p /made && /bin/busybox echo hi > /made/file"]""",
        "",
    ),
    # --- More RUN --mount ---------------------------------------------------
    (
        "mount-bind-defaults",
        "",
        """FROM @ALPINE@
RUN --mount=type=bind,target=/ctx find /ctx -path /ctx/Dockerfile -prune -o -print | sort > /ctx-list
RUN --mount=target=/m2 test -f /m2/input/a && touch /default-type
CMD ["cat", "/ctx-list"]""",
        "/ctx/input/sub/file",
    ),
    (
        "mount-cache-from-stage",
        "",
        """FROM @ALPINE@ AS seed
RUN mkdir /seed && echo seeded > /seed/v
FROM @ALPINE@
RUN --mount=type=cache,id=compat-seeded,target=/c,from=seed,source=/seed cat /c/v > /from-seed
CMD ["cat", "/from-seed"]""",
        "seeded",
    ),
    (
        "mount-multiple",
        "",
        """FROM @ALPINE@
RUN --mount=type=bind,source=input,target=/in --mount=type=cache,id=compat-multi,target=/cache \\
    --mount=type=tmpfs,target=/nested/stub/dir \\
    cp /in/a /cache/a && cp /cache/a /nested/stub/dir/a && cp /nested/stub/dir/a /result
CMD ["cat", "/result"]""",
        "a",
    ),
    # --- More multi-stage ----------------------------------------------------
    (
        "stage-copy-symlink-source",
        "",
        """FROM @ALPINE@ AS build
RUN mkdir /out && echo t > /out/target && ln -s target /out/link && ln -s /out /outlink
FROM scratch
COPY --from=build /out/link /followed
COPY --from=build /out/ /tree/
COPY --from=build /outlink/target /through-link""",
        "",
    ),
    (
        "stages-diamond",
        "",
        """FROM @ALPINE@ AS a
RUN echo a > /a
FROM @ALPINE@ AS b
RUN echo b > /b
FROM a AS c
COPY --from=b /b /b
RUN cat /a /b > /ab
FROM scratch
COPY --from=c /ab /
COPY --from=a /a /""",
        "",
    ),
    # --- BuildKit defaults that pod and crun now follow ------------------------
    # Not NoNewPrivs: a pod `--network=none` filter needs it without
    # CAP_SYS_ADMIN. Not mknod either: rootless crun cannot make devices.
    (
        "run-capabilities",
        "",
        """FROM @ALPINE@
RUN grep -E '^Cap(Prm|Eff|Bnd)' /proc/self/status > /caps
CMD ["cat", "/caps"]""",
        "CapEff",
    ),
    (
        "mount-tmpfs-size",
        "",
        """FROM @ALPINE@
RUN --mount=type=tmpfs,target=/scratch,size=16m \
    echo temp > /scratch/x && test -f /scratch/x && echo sized > /sized
CMD ["cat", "/sized"]""",
        "sized",
    ),
    (
        "mount-cache-directory",
        "",
        """FROM @ALPINE@
RUN --mount=type=cache,id=compat-directory,target=/cache \
    test -d /cache && test ! -L /cache && echo kept > /cache/v \
    && mv /cache/v /cache/w && ln -f /cache/w /cache/x && echo directory > /checked
RUN --mount=type=cache,id=compat-directory,target=/cache cat /cache/x >> /checked
CMD ["cat", "/checked"]""",
        "kept",
    ),
    (
        "run-hardlinks-across-layers",
        "",
        """FROM @ALPINE@
RUN mkdir /hl && echo one > /hl/a && ln /hl/a /hl/b
RUN ln /hl/a /hl/c && echo two > /hl/new && ln /hl/new /hl/new-link
RUN ln /bin/busybox /usr/local/bin/bb
CMD ["cat", "/hl/a", "/hl/b", "/hl/c", "/hl/new-link"]""",
        "two",
    ),
    (
        "run-network-none-loopback",
        "",
        """FROM @ALPINE@
RUN --network=none sh -c 'nc -l -p 8080 -s 127.0.0.1 > /loopback & sleep 1; \
    echo hello | nc -w 2 127.0.0.1 8080; wait' && grep -q hello /loopback
RUN --network=none sh -c 'echo udp | nc -u -w 1 127.0.0.1 9 || true' \
    && ip -o link show lo | grep -o 'lo:' > /interfaces
USER nobody
RUN --network=none sh -c 'nc -l -p 8081 -s 127.0.0.1 > /tmp/user & sleep 1; \
    echo user | nc -w 2 127.0.0.1 8081; wait' && grep -q user /tmp/user
CMD ["cat", "/loopback", "/interfaces", "/tmp/user"]""",
        "user",
    ),
]

def populate(case, path):
    """Write the default context, the case fixture and its Dockerfile."""
    _context(path)
    if case.fixture:
        FIXTURES[case.fixture](path)
    (path / "Dockerfile").write_text(case.dockerfile)
    return path


CASES = [(n, f, recipe.replace("@ALPINE@", ALPINE), e) for n, f, recipe, e in CASES]


def validate():
    """Catch mistakes in the table before any build."""
    seen = set()
    for name, fixture, recipe, _ in CASES:
        assert name not in seen, name
        seen.add(name)
        assert not fixture or fixture in FIXTURES, name
        assert recipe.lstrip().upper().startswith(("FROM", "ARG", "#")), name
    return True
