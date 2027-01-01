# vissue

<p align="center">
  <img src="assets/logo.svg" width="176" alt="vissue mark: a ready teal node with coral edges to two waiting issues">
</p>

[![CI](https://github.com/leidarljos/vissue/actions/workflows/ci_test.yml/badge.svg)](https://github.com/leidarljos/vissue/actions/workflows/ci_test.yml)
[![crates.io](https://img.shields.io/crates/v/vissue-cli.svg)](https://crates.io/crates/vissue-cli)
[![docs.rs](https://docs.rs/vissue-core/badge.svg)](https://docs.rs/vissue-core)
[![MSRV](https://img.shields.io/badge/MSRV-1.89-blue.svg)](https://www.rust-lang.org/)
[![license](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![docs](https://img.shields.io/badge/docs-vissue.rgoswami.me-teal.svg)](https://vissue.rgoswami.me)

**What does this issue stand on, and who agrees?** vissue is an issue tracker
that is a directory of Org files: one file per project, one heading per issue.
The files diff, merge and grep with the repository they live in, and Emacs
reads them with nothing installed. A command line and a Model Context Protocol
server share one library, and there is no second store.

## Install

```console
$ cargo binstall vissue-cli   # the `vissue` command
$ cargo binstall vissue-mcp   # the MCP server, same version
$ cargo binstall vissue-hud   # summonable overlay, optional
```

`cargo install --locked` takes the same names and builds from source. In a
checkout, `cargo install --locked --path crates/vissue-cli` installs that tree.
The [releases page](https://github.com/leidarljos/vissue/releases) has an
archive for each Linux and macOS target, with its `.sha256` file.

## First minute

```console
$ mkdir -p /tmp/vissue-demo && cd /tmp/vissue-demo
$ export VISSUE_ROOT=$PWD
$ export VISSUE_NO_ROUTE=1

$ vissue create --project parser "Reject a manifest with no header"
project: parser
parser-k29f  TODO  [#C]  Reject a manifest with no header
file: /tmp/vissue-demo/Software/parser/issues.org

$ vissue create --project parser --priority A "Publish the release notes"
project: parser
parser-3xq7  TODO  [#A]  Publish the release notes
file: /tmp/vissue-demo/Software/parser/issues.org

$ vissue update parser-3xq7 --block parser-k29f
parser-3xq7: state TODO -> BLOCKED (auto on block), blocked_by += parser-k29f

$ vissue ready
parser-k29f            TODO      [#C]  Reject a manifest with no header
```

`ready` lists what is ready to claim now. The
[tutorial](https://vissue.rgoswami.me/getting-started) goes on to work an issue,
name what it made, and close it.

## Guarantees

- The file is the database: `<root>/Software/<project>/issues.org`. The root
  comes from `--root`, `VISSUE_ROOT` or a table that routes projects to checkouts.
- `:PARENT:` groups issues under a plan and `:BLOCKED_BY:` orders them. `claim`
  is the lock, so two agents do not take the same one.
- `recall` prints what an issue depends on, `:DEEDS:` names what its work
  produced, and `consensus` weighs the ballots cast on it.
- `vissue update ID --state DONE --if-gen "$(vissue gen)"` writes only if nobody
  else wrote in between. `vissue events` is the log of writes.
- Agents write through the command line or the MCP server, and
  never `Write` or `StrReplace` an `issues.org`.

## Documentation

| Page | What it answers |
|---|---|
| [Getting started](https://vissue.rgoswami.me/getting-started) | An empty directory to a backlog two workers share |
| [How-to](https://vissue.rgoswami.me/howto) | One task at a time: split a plan, share, watch, fold, project, validate |
| [Reference](https://vissue.rgoswami.me/reference) | Commands, properties, config, export schema, exit statuses |
| [Control](https://vissue.rgoswami.me/control) | Unix socket protocol, `serve`, the terminal board and the HUD |
| [Explanation](https://vissue.rgoswami.me/explanation) | Why the file is the database, what `recall` and `consensus` are, and the sources |
| [Emacs](https://vissue.rgoswami.me/emacs) | The agenda, tag search, and `id:` links, with nothing installed |
| [Org syntax](https://vissue.rgoswami.me/org-syntax) | Org 9.8 mapped onto an `issues.org` |
| [Org ecosystem](https://vissue.rgoswami.me/ecosystem) | ELPA / MELPA names the tracker owns, reads, or preserves |

## Contributing

[CONTRIBUTING.md](CONTRIBUTING.md) has the hooks, the lints and the interop
checks. [CITATION.cff](CITATION.cff) says how to cite this work.

## License

MIT. See [LICENSE](LICENSE).
