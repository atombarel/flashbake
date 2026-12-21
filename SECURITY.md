# Security policy

## Supported versions

Flashbake is experimental. Only the latest release receives security fixes.

| Version | Supported |
|---|---|
| 0.1.x, latest release | Yes |
| Older releases | No |

## Report a vulnerability

Do not open a public issue, discussion or pull request.

Report the vulnerability privately through [GitHub security advisories](https://github.com/atombarel/flashbake/security/advisories/new). Include:

- The affected version (`flashbake --version`) and platform.
- The runtime: sandboxed (`crun`) or in place (`pod`).
- A Dockerfile, a context or a command that reproduces the problem.
- What an attacker controls and what they gain.

You will get an answer within 7 days. Once the problem is confirmed, a fix and an advisory are published together. You will be credited unless you ask otherwise.

## Scope

The [security model](README.md#runtimes-and-security) defines what each runtime protects.

These are vulnerabilities:

- A `RUN` in the sandboxed runtime that reaches the host, other builds or files outside its sandbox.
- Registry credentials, build secrets (`RUN --mount=type=secret`) or SSH agents exposed in an image layer, the cache, the logs or another build.
- A build context, archive, Git source, image or registry response that writes outside the intended directory, for example through path traversal or symbolic links.
- A cached layer or image that is not verified against its digest.
- The in-place runtime starting outside a disposable container, despite the checks described in the README.

These are not vulnerabilities, because they are documented behavior:

- A `RUN` in the in-place runtime that reads the token, variables or credentials of the job container. That runtime runs the Dockerfile with the same power as the job script.
- Code in a trusted Dockerfile or base image that does what it was written to do.
- A denial of service caused by a Dockerfile that consumes CPU, memory or disk.
