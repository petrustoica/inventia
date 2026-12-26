# Inventia

Inventia is a parametric CAD program for parts, assemblies and drawings, with built-in version control and optional real-time collaboration through a server you host yourself. It is written in Rust and uses [OpenCASCADE](https://dev.opencascade.org/) for exact geometry.

> **v0.0.1, alpha.** This is the first release. Expect bugs and missing features, and do not trust it with work you cannot afford to lose. File formats, databases and the network protocol will change between versions **without migration**: a newer version may refuse to open data from an older one. Export anything important to STEP.

## What it does

- **Part design**: constrained 2D sketches with lines, arcs and splines, extrude, revolve, sweep, loft, holes for metric screws, fillet, chamfer, shell, patterns, mirror, booleans, reference planes, variables and expressions, configurations. STEP import and export, DXF export of planar faces.
- **Surfaces, sheet metal, frames**: surfaces from lines and edges, cut, sewn and thickened; folded parts with flat patterns and bend lines in DXF; welded frames from sketch lines with mitred corners and a cut list.
- **Assemblies**: insert parts from the same or another document, or whole assemblies that keep following their own tab, and position them with mates, using mate references on edges, faces or the part's origin.
- **Drawings**: projected views with hidden lines, dimensions, center marks, centerlines and labels, exported to PDF and DXF.
- **Simulation (FEA)**: linear static stress analysis with fixtures, loads and contacts, and an early topology optimization. It is a design aid, not a validated solver; check results that matter with another tool.
- **Version control**: every edit is a commit. Undo, history, named versions, branches and merges are part of the document.
- **Collaboration**: work offline by default, or run your own hub to sync documents between computers, edit together, manage teams and share by link or permission.
- **Python scripts**: write custom features in Python. A script that came from somebody else stays blocked until you have looked at it and trusted it.
- **AI chat** (desktop): connect Claude, OpenAI, Gemini, OpenRouter or a local model (Ollama, LM Studio) and describe what you want; it models, checks its work and writes Python scripts, which you approve. Give it pictures, and let it look up datasheets on the internet (Claude, OpenAI, OpenRouter).
- **MCP server**: lets an AI agent read documents and, if you allow it, edit features, run Python scripts and export STEP files.

### Platforms

| | Status |
| :--- | :--- |
| Windows 10 / 11, x64 | Main platform: installer and portable ZIP |
| Linux, x64 | Experimental, lightly tested: AppImage and tar.gz |
| Web browser | The full app after signing in to a self-hosted hub (Chrome, Edge, Firefox). No STEP import and no custom Python features there |

macOS is not supported.

### Known limits of this release

- There is no sheet metal, surfacing or threads yet, and drawings have one sheet and no section views.
- A hub has no storage quotas, and anyone who can reach it can register unless you start it with `--invite-only`. Do not put one on the open internet for people you do not know.
- Trusted Python scripts run with your full user rights; there is no sandbox. Custom scripts need Python 3 installed.

## Build from source

### Requirements

| Tool | Windows x64 | Linux x64 |
| :--- | :--- | :--- |
| Rust | stable, 1.88 or newer ([rustup](https://rustup.rs)) | same |
| C++17 compiler | Visual Studio 2022 or its Build Tools, "Desktop development with C++" | GCC or Clang |
| Python | 3.9 or newer | 3.9 or newer |
| CMake | not needed | needed, with make (OpenCASCADE is built from source) |
| Graphics | a GPU with Direct3D 12 or Vulkan | Vulkan |
| Only for packaging | [NSIS](https://nsis.sourceforge.io) for the installer | `appimagetool` (the script can fetch it) |

### Get it running

```powershell
git clone https://github.com/petrustoica/inventia.git
cd inventia

# Once: OpenCASCADE 8.0.2 into vendor/ (downloaded on Windows, compiled on Linux, which takes a while)
python deploy/setup_occt.py

# The desktop app starts the server program next to it, so build both
cargo build --release -p inventia-server -p inventia-client
cargo run --release -p inventia-client
```

On Linux use `python3` if there is no `python`.

### Other commands

```powershell
cargo test --workspace                       # all tests
python tools/check-docs.py                   # after editing docs

# A collaboration hub. Computers other than this one connect with TLS
cargo run --release -p inventia-server -- --hub --bind 0.0.0.0:7979 --data ./inventia_hub

cargo build --release -p inventia-mcp        # MCP server
python deploy/build_web.py                   # browser app into dist/web
python deploy/build_installer.py             # packages into dist/
```

Setting up a hub: [`apps/server/src/hub/README.md`](./apps/server/src/hub/README.md). Browser app: [`apps/web/README.md`](./apps/web/README.md). MCP: [`apps/mcp/README.md`](./apps/mcp/README.md).

## Finding your way around

Libraries are in `crates/`, programs in `apps/`, packaging in `deploy/`. Start with [`docs/architecture.md`](./docs/architecture.md); [`docs/PROJECT.md`](./docs/PROJECT.md) is the technical reference, [`docs/DECISIONS.md`](./docs/DECISIONS.md) explains the choices behind it, and [`AGENTS.md`](./AGENTS.md) has the rules for contributing and the map of all packages.

## License

[GNU Affero General Public License v3.0 or later](./LICENSE) (`AGPL-3.0-or-later`). You may use, study, change and share Inventia, also commercially. If you distribute a changed version, or let others use one over a network, you must offer them its source code under the same license. There is no warranty.

OpenCASCADE is used under the LGPL 2.1 with its exception; release packages contain the license notices of the bundled libraries (`THIRD_PARTY_LICENSES.txt`).
