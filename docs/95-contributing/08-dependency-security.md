# Dependency security

Dependabot alerts and automatic security update PRs are enabled for this
repository. Weekly version updates are configured separately in
`.github/dependabot.yml`.

Run `pnpm audit` from the repository root after changing JavaScript dependencies.
The root `pnpm-lock.yaml` owns the entire workspace, including the UI, docs,
ACP image, chat package, and SDK. Do not add a second lockfile under `ui/`.
The targeted overrides in `pnpm-workspace.yaml` keep dependencies patched when
their parents still pin an affected release line.

Rust HTTP clients use the current Rustls transport. AWS SDK dependencies disable
their legacy `rustls` feature while retaining `default-https-client`, Tokio, and
any other default capabilities. The legacy feature adds the retired Rustls 0.21
transport even when the current HTTPS client is also enabled. The Pub/Sub client
uses the original maintainer's renamed `gcloud-*` packages, as described in the
[upstream migration instructions](https://github.com/yoshidan/google-cloud-rust#announcement).

## ZIP advisory remediation

The runtime now uses Monty 1.7.0, Ruff/Ty 0.0.21, and ZIP 9.9.0. Neither
`zip 0.6.6` nor `zip 8.6.0` remains in the root Cargo graph. The separate PyPI
Monty executable is no longer bundled in the image; execution uses the
Bazel-built embedded worker. This removes the affected versions rather than
relying on the reachability exceptions below.

Upgrade the Monty pool, protocol, types, and allocator together: their exact
versions share the internal worker protocol. Rust 1.98 is required. The lockfile
retains Salsa and both macro crates at 0.28.5, matching Monty 1.7.0's published
lockfile; 0.28.7's tracked-function macro is incompatible with Ty 0.0.21.

ZIP 9.9.0 also includes fixes newer than the original five alerts. Do not
downgrade to Monty's upstream ZIP 9.5.1 lockfile pin: later
[archive-parsing](https://github.com/zip-rs/zip2/security/advisories/GHSA-w972-8m6f-772m)
and [parallel-extraction](https://github.com/zip-rs/zip2/security/advisories/GHSA-x24g-r8f6-4c7c)
advisories affect that version.

## Previous ZIP reachability assessment — December 1, 2026

The following advisories applied to the former lockfile. They were assessed as
unreachable with attacker-controlled input before the dependency upgrade:

| GitHub alert | Advisory | Affected operation |
| --- | --- | --- |
| [304](https://github.com/impalasys/talon/security/dependabot/304) | [GHSA-m665-v7pm-7grj](https://github.com/advisories/GHSA-m665-v7pm-7grj) | Extracting a ZIP with inconsistent local and central headers |
| [306](https://github.com/impalasys/talon/security/dependabot/306) | [GHSA-hjqx-j4rw-g7xv](https://github.com/advisories/GHSA-hjqx-j4rw-g7xv) | Extracting malicious symlinks to disk |
| [307](https://github.com/impalasys/talon/security/dependabot/307) | [GHSA-9hj8-73fh-9963](https://github.com/advisories/GHSA-9hj8-73fh-9963) | Decoding attacker-controlled legacy compression metadata |
| [308](https://github.com/impalasys/talon/security/dependabot/308) | [GHSA-8hxf-qr8p-62x4](https://github.com/advisories/GHSA-8hxf-qr8p-62x4) | Authenticating an encrypted archive truncated by an attacker |
| [309](https://github.com/impalasys/talon/security/dependabot/309) | [GHSA-q7v9-x93c-xqv3](https://github.com/advisories/GHSA-q7v9-x93c-xqv3) | Extracting an attacker-controlled symlink target |

The former dependency paths were `monty-proto 0.0.21` → `monty-type-checking 0.0.21` →
`ruff_db 0.0.3` / `ty_vendored 0.0.2` → `zip 8.6.0`, and
`monty-typeshed 0.0.21` → `zip 0.6.6`.

The Monty Typeshed and Ty vendored build scripts create ZIPs from the Python
stub files bundled in their checksummed crate sources. Both libraries embed
those generated ZIPs with `include_bytes!` and open them through
`VendoredFileSystem::new_static(TYPESHED_ZIP_BYTES)`. Ruff reads entries into its
in-memory vendored filesystem. This path does not accept user-provided archives
and does not call `ZipArchive::extract` to write files to disk. The direct
`ZipArchive` reads in Monty Typeshed and Ty vendored are tests of those same
embedded bytes; their build scripts write archives from the bundled sources.

That was a reachability assessment, not a claim that those ZIP versions were
patched. Reassess archive handling whenever Monty, Ruff, Typeshed, or ZIP changes,
or before adding any archive input, disk extraction, or encrypted-archive
support. Reopen the alerts if an affected path becomes reachable.
