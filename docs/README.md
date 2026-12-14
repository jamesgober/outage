<h1 align="center">
    <img width="99" alt="Rust logo" src="https://raw.githubusercontent.com/jamesgober/rust-collection/72baabd71f00e14aa9184efcb16fa3deddda3a0a/assets/rust-logo.svg">
    <br>
    <b>outage</b>
    <br>
    <sub><sup>DOCUMENTATION</sup></sub>
</h1>
<div align="center">
    <sup>
        <a href="../README.md" title="Project Home"><b>HOME</b></a>
        <span>&nbsp;│&nbsp;</span>
        <span>DOCS</span>
        <span>&nbsp;│&nbsp;</span>
        <a href="./API.md" title="API Reference"><b>API</b></a>
    </sup>
</div>

<br>

| Document | What it covers |
|---|---|
| [Crash model](./CRASH-MODEL.md) | The rules a crash follows on each backend and on each platform, why each rule is what it is, and what is left out |
| [API reference](./API.md) | Every public item with its behaviour, errors and examples |
| [Changelog](../CHANGELOG.md) | What changed in each version |
| [Release notes](./release/) | One page for each version from 0.4.0: what it was for, and what to change when upgrading |
| [Survey](./SURVEY.md) | The kernel backend against nine published storage crates on ext4 and XFS, whole writes and one power cut: versions, workloads, states checked, results, and what a pass does not mean |
| [Architecture](./ARCHITECTURE.md) | The modules, what happens during one run on each backend, what is held in memory, and the design choices |
| [Performance](./PERFORMANCE.md) | States a second against the size of the store, the length of the workload and the bytes not yet synced, with the command that measures them |
| [Platform notes](./PLATFORM-NOTES.md) | What runs on Linux, macOS and Windows, what the kernel backend needs, and what CI runs |
| [Security](./SECURITY.md) | What is trusted, what the kernel backend runs as root, the work directory, and what a run leaves behind |
| [What 1.0 would freeze](./STABILITY-1.0.md) | The names and the behaviour a 1.0 would hold to, what it would leave free, how the calls that were open in the beta were settled, and what 1.0 still waits for |
| [Three real findings](../cases/wal-db/README.md) | wal-db 1.4.0 and 1.4.1, 1.5.0 and 1.6.0, then 1.6.0 and 1.6.1, from crates.io: what outage found, what each fix changed, and what was never shown |
| [A crate with its own I/O](../cases/store-io/README.md) | store-io 0.6.1 from crates.io on the kernel backend, with torn writes, a second crash and a failing device: why the in-process backend cannot reach it, what the run covers and what it leaves out |

## Where to start

1. Read the quick start in the [project README](../README.md).
2. Read the [crash model](./CRASH-MODEL.md) before trusting a pass or a failure: a pass means "no explored state of this model breaks the rule", and the model's limits are part of that sentence.
3. Run `cargo run --example planted_bugs` to see what a report looks like for nine known bugs.
