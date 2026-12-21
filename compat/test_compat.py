import io
import json
import tarfile
import tempfile
import time
import unittest
from argparse import Namespace
from pathlib import Path

from catalog import Case, cases, materialize
from report import aggregate, render
import run
from run import differences, manifest, metadata, select


class CompatibilityTests(unittest.TestCase):
    def test_local_suites_need_no_upstream_project(self):
        selected = select(Namespace(suite="local", quick=False, case=None, shard=0, shards=1))
        suites = {c.suite for c in selected}
        self.assertEqual(suites, set(run.LOCAL))
        self.assertIn("dockerfile", suites)
        self.assertFalse(any(c.name in run.PROJECTS for c in selected))
        pair = select(Namespace(suite="core,dockerfile", quick=False, case=None, shard=0, shards=1))
        self.assertEqual({c.suite for c in pair}, {"core", "dockerfile"})

    def test_synthetic_cases_are_well_formed(self):
        import synthetic

        self.assertTrue(synthetic.validate())
        with tempfile.TemporaryDirectory() as work:
            for case in [c for c in cases() if c.suite == "dockerfile"]:
                path = Path(work) / case.name
                path.mkdir()
                context = materialize(case, path)
                self.assertEqual((context / "Dockerfile").read_text(), case.dockerfile)
                self.assertNotIn("@ALPINE@", case.dockerfile)

    def test_catalog(self):
        names = set()
        recipes = set()
        for case in cases():
            self.assertNotIn(case.name, names)
            names.add(case.name)
            if case.context:
                with tempfile.TemporaryDirectory() as work:
                    context = materialize(case, Path(work))
                    self.assertTrue((context / "Dockerfile").exists())
                    if case.name == "public-nginx":
                        self.assertIn("listen 18080;", (context / "nginx.conf").read_text())
            elif case.suite == "copy":
                self.assertNotIn(case.dockerfile, recipes)
                recipes.add(case.dockerfile)
        self.assertEqual(len(recipes), 500)

    def test_dispatch_cases(self):
        from argparse import ArgumentTypeError

        from run import dispatch_cases

        self.assertIsNone(dispatch_cases(""))
        self.assertEqual(dispatch_cases("config, petclinic,config"), ["config", "petclinic"])
        with self.assertRaises(ArgumentTypeError):
            dispatch_cases("config,typo")

    def test_shards(self):
        names = [c.name for c in cases() if c.suite == "copy"]
        distributed = [
            c.name
            for i in range(5)
            for c in select(Namespace(suite="copy", quick=False, case=None, shard=i, shards=5))
        ]
        self.assertCountEqual(distributed, names)
        quick = select(Namespace(suite="copy", quick=True, case=None, shard=0, shards=1))
        self.assertEqual(
            {c.name.split("-")[1] for c in quick}, {"file", "stage", "link", "glob", "tree"}
        )

    def test_official_images(self):
        from upstream import OFFICIAL

        opts = Namespace(suite="official", quick=False, case=None, shard=0, shards=1)
        images = select(opts)
        self.assertCountEqual([c.name for c in images], OFFICIAL)
        self.assertGreaterEqual(len({entry["repo"] for entry in OFFICIAL.values()}), 40)
        self.assertEqual(len({entry["label"] for entry in OFFICIAL.values()}), len(images))
        self.assertLessEqual(2 * (len(images) + 8 + 6), 256)
        for case in images:
            source = OFFICIAL[case.name]
            self.assertTrue(source["original"] and case.paths and case.expected)
            self.assertRegex(source["sha256"], r"^[0-9a-f]{64}$")
            if "release" in source:
                for arch in ("amd64", "arm64"):
                    self.assertRegex(source["release"][arch], r"^[0-9a-f]{64}$")
        opts.quick = True
        self.assertCountEqual(
            [c.name for c in select(opts)], ["official-prometheus", "official-traefik"]
        )
        page, summary = render(
            [
                {
                    "name": "official-postgres",
                    "suite": "official",
                    "platform": "linux/arm64",
                    "status": "pass",
                }
            ],
            "rev",
        )
        self.assertIn("1 / 1 official images", summary)
        self.assertIn("/17/bookworm/Dockerfile", page)

    def test_layer_filter_includes_passing_cases(self):
        audit = {
            "entries": 2,
            "common_layers": 1,
            "differences": 1,
            "groups": {"content": {"count": 1, "examples": ["/var/log/apt"]}},
        }
        page, _ = render(
            [
                {
                    "name": "config",
                    "suite": "core",
                    "platform": "linux/arm64",
                    "status": "pass",
                    "layer_check": audit,
                }
            ],
            "rev",
        )
        self.assertIn('data-pass="1" data-layers="1"', page)
        self.assertIn("Layer diffs<span>1</span>", page)
        self.assertRegex(page, 'data-search="[^"]*/var/log/apt')

    def test_official_probes(self):
        from run import matches_response

        images = {c.name: c for c in cases() if c.suite == "official"}
        self.assertTrue(matches_response(images["official-grafana"], b'{"database":"ok"}'))
        self.assertFalse(
            matches_response(images["official-grafana"], b'{"database":"failed","other":"ok"}')
        )
        query = b'{"status":"success","data":{"result":[{"value":[42,"42"]}]}}'
        self.assertTrue(matches_response(images["official-prometheus"], query))
        self.assertFalse(
            matches_response(images["official-prometheus"], query.replace(b'"42"', b'"43"'))
        )

    def test_project_matrix(self):
        from upstream import PROJECTS

        for quick, count in [(False, 8), (True, 4)]:
            selected = select(Namespace(suite="all", quick=quick, case=None, shard=0, shards=1))
            self.assertFalse(any(c.suite == "copy" for c in selected))
            expected = [c.name for c in selected if c.suite == "projects"]
            names = []
            for i in range(count):
                part = select(
                    Namespace(suite="projects", quick=quick, case=None, shard=i, shards=count)
                )
                self.assertTrue(part)
                for c in part:
                    self.assertTrue(c.paths and c.expected)
                    self.assertRegex(PROJECTS[c.name]["sha256"], r"^[0-9a-f]{64}$")
                    names.append(c.name)
            self.assertCountEqual(names, expected)

    def test_project_must_pass_on_every_architecture(self):
        rows = [
            {"name": "redis", "suite": "projects", "platform": "linux/" + arch, "status": state}
            for arch, state in [("amd64", "pass"), ("arm64", "diff")]
        ]
        page, summary = render(rows, "test")
        self.assertIn("0 / 1 projects", summary)
        self.assertIn("redis/redis", page)
        rows[1]["status"] = "pass"
        self.assertIn("1 / 1 projects", render(rows, "test")[1])

    def test_bad_source_is_rejected_before_extraction(self):
        from unittest.mock import patch

        from upstream import unpack

        def fake_curl(args, **kwargs):
            Path(args[-1]).write_bytes(b"not the expected release")

        with (
            tempfile.TemporaryDirectory() as work,
            patch("upstream.subprocess.run", fake_curl),
            self.assertRaisesRegex(ValueError, "checksum mismatch"),
        ):
            unpack({"repo": "test/example", "ref": "v1", "sha256": "0" * 64}, Path(work) / "source")

    def test_empty_entrypoint(self):
        def config(value):
            return metadata({"Config": {"Entrypoint": value}})

        self.assertEqual(config(None), config([]))
        self.assertNotEqual(config([]), config(["/bin/sh"]))

    def test_arm_variant(self):
        image = {"Config": {}, "Architecture": "arm64"}
        self.assertEqual(metadata(image), metadata(dict(image, Variant="v8")))
        self.assertNotEqual(metadata(image), metadata(dict(image, Variant="v9")))

    def test_python_bytecode(self):
        from run import file_digest

        def digest(stamp, flags=0, size=6, code=b"code", name="/__pycache__/a.pyc"):
            header = b"xx\r\n" + b"".join(v.to_bytes(4, "little") for v in (flags, stamp, size))
            return file_digest(io.BytesIO(header + code), name)

        self.assertEqual(digest(1), digest(2))
        self.assertNotEqual(digest(1, flags=3), digest(2, flags=3))
        self.assertNotEqual(digest(1), digest(1, size=7))
        self.assertNotEqual(digest(1), digest(1, code=b"other"))
        self.assertNotEqual(digest(1, name="/data"), digest(2, name="/data"))

    def test_runtimes_share_only_the_reference(self):
        from unittest.mock import patch

        from run import run

        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            (root / "Dockerfile").write_text("FROM scratch")
            case = Case("sample", "official")
            opts = Namespace(out=root, platform="linux/amd64", bin="test")
            shared = {"work": root}
            with (
                patch("run.materialize", return_value=root) as prepare,
                patch("run.evaluate", return_value=({}, {})) as evaluate,
            ):
                rows = [run(case, opts, r, shared) for r in ("crun", "pod")]
            prepare.assert_called_once()
            self.assertEqual(
                [x.args[0] for x in evaluate.call_args_list], ["buildkit", "native", "pod"]
            )
            (root / "results.jsonl").write_text("".join(json.dumps(r) + "\n" for r in rows))
            for runtime in ["crun", "pod"]:
                results = aggregate(root, [case], [opts.platform], runtime)
                self.assertEqual(results[0]["builder"], runtime)

    def test_seconds_measure_only_the_build(self):
        from unittest.mock import patch

        from run import run

        def build(*args):
            args[-1]["build"] = 1.5
            time.sleep(0.05)
            return {}, {}

        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            (root / "Dockerfile").write_text("FROM scratch")
            opts = Namespace(out=root, platform="linux/amd64", bin="test")
            with (
                patch("run.materialize", return_value=root),
                patch("run.evaluate", side_effect=build),
            ):
                row = run(Case("sample", "official"), opts)
        self.assertEqual(row["seconds"], {"buildkit": 1.5, "native": 1.5})
        self.assertTrue(all(v >= 0.05 for v in row["wall_seconds"].values()))

    def test_variance_gate(self):
        from run import blocking, file_digest

        self.assertTrue(blocking({"status": "variable"}))
        self.assertTrue(blocking({"status": "diff", "known_variance": True}))
        self.assertFalse(blocking({"status": "variable", "known_variance": True}))
        path = "/usr/local/rustup/toolchains/stable/lib/rustlib/components"

        def components(data):
            return file_digest(io.BytesIO(data), path)

        self.assertEqual(components(b"a\nb\n"), components(b"b\na\n"))
        self.assertNotEqual(components(b"a\nb\n"), components(b"a\na\nb\n"))

    def test_reference_repeat(self):
        from unittest.mock import patch

        from run import run

        def result(digest, mode=0o755):
            return {}, {"/binary": ("0", 0, 0, mode, "", digest)}

        for native, repeat, state, builds in [
            (result("a"), result("x"), "pass", 2),
            (result("b"), result("a"), "diff", 3),
            (result("b"), result("c"), "variable", 3),
            (result("b", 0o700), result("b"), "diff", 2),
            (result("b"), result("b", 0o700), "diff", 3),
        ]:
            with tempfile.TemporaryDirectory() as work:
                root = Path(work)
                (root / "Dockerfile").write_text("FROM scratch")
                opts = Namespace(out=root, platform="linux/amd64", bin="test")
                with (
                    patch("run.materialize", return_value=root),
                    patch("run.evaluate", side_effect=[result("a"), native, repeat]) as evaluate,
                ):
                    row = run(Case("sample", "official"), opts)
                    self.assertEqual(row["status"], state)
                    self.assertEqual(evaluate.call_count, builds)
                    if builds == 3:
                        self.assertEqual(evaluate.call_args.args[0], "buildkit")

    def test_manifest(self):
        with tempfile.TemporaryDirectory() as work:
            path = Path(work) / "root.tar"

            def snapshot(data=b"a", uid=1, mode=0o644, mtime=1, link="file"):
                with tarfile.open(path, "w") as tar:
                    f = tarfile.TarInfo("app/file")
                    f.size, f.uid, f.mode, f.mtime = len(data), uid, mode, mtime
                    tar.addfile(f, io.BytesIO(data))
                    sym = tarfile.TarInfo("app/link")
                    sym.type, sym.linkname = tarfile.SYMTYPE, link
                    tar.addfile(sym)
                    tar.addfile(tarfile.TarInfo("apple/file"))
                return manifest(path, ("/app",))

            ref = snapshot()
            self.assertEqual(set(ref), {"/app/file", "/app/link"})
            self.assertEqual(ref, snapshot(mtime=2))
            for variant in (
                snapshot(data=b"b"),
                snapshot(uid=0),
                snapshot(mode=0o600),
                snapshot(link="elsewhere"),
            ):
                self.assertEqual(len(differences(ref, variant)), 1)
            with self.assertRaises(ValueError):
                manifest(path, ("/missing",))

    def test_shared_docker_reference_and_independent_verdicts(self):
        with tempfile.TemporaryDirectory() as work:
            folder = Path(work)
            path = folder / "results.jsonl"
            args = folder, [Case("config", "core")], ["linux/amd64"], "both"
            crun = {
                "name": "config",
                "suite": "core",
                "platform": "linux/amd64",
                "builder": "crun",
                "status": "pass",
                "seconds": {"buildkit": 12, "native": 5},
            }
            path.write_text(json.dumps(crun) + "\n")
            rows = aggregate(*args)
            self.assertEqual((rows[1]["builder"], rows[1]["status"]), ("pod", "missing"))
            pod = dict(crun, builder="pod", status="diff")
            path.write_text(json.dumps(crun) + "\n" + json.dumps(pod) + "\n")
            page, summary = render(aggregate(*args), "rev", "both")
            self.assertIn("config | linux/amd64 | ready | pass | diff", summary)
            self.assertIn("0 / 1 checks", summary)
            self.assertEqual(page.count("<em>Docker BuildKit</em>12.0s"), 1)
            self.assertIn("Flashbake pod · matches Docker", page)
            for row in (crun, pod):
                row["status"] = "buildkit-error"
            _, summary = render([crun, pod], "rev", "both")
            self.assertIn("failed | untested | untested", summary)

    def test_incomplete_report_and_escaping(self):
        with tempfile.TemporaryDirectory() as work:
            path = Path(work) / "results.jsonl"
            row = {
                "name": "example",
                "suite": "core",
                "platform": "linux/amd64",
                "status": "diff",
                "sample": ["<script>"],
            }
            path.write_text(json.dumps(row) + "\n")
            args = Path(work), [Case("example", "core")], ["linux/amd64", "linux/arm64"]
            rows = aggregate(*args)
            self.assertEqual(rows[1]["status"], "missing")
            page, summary = render(rows, "test")
            self.assertIn("0 / 1 checks", summary)
            self.assertIn("&lt;script&gt;", page)
            self.assertNotIn("<script>", page.split("<footer>")[0])
            path.write_text(path.read_text() * 2)
            with self.assertRaises(ValueError):
                aggregate(*args)
