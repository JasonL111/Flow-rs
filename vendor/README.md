# AccessKit on Linux

Flow uses the unmodified public AccessKit API through eframe and winit. The
published Unix adapter selected by this version of winit still needs zbus 5.
The root Cargo patch selects a local port of that adapter, with its AT-SPI
translation layer as a path dependency. Both are private to this build.

## Source and scope

Both crates come from [AccessKit commit f40dfc0](https://github.com/AccessKit/accesskit/tree/f40dfc01a0c0e76de535969f82fb35e19513737d/platforms).
Their original MIT and Apache-2.0 license files are included. The checksums
below refer to the unmodified crates.io archives.

| Crate | SHA-256 |
| --- | --- |
| [accesskit_unix 0.21.1](https://crates.io/crates/accesskit_unix/0.21.1) | `b016ca8db0ea0ea2ceff29a9d6240391492d960716aa471967c00e8cc8cb197c` |
| [accesskit_atspi_common 0.18.1](https://crates.io/crates/accesskit_atspi_common/0.18.1) | `1e8c61bee90b42a772d39d06a740207dc71a4e780004ace1db8d99fb1baaa954` |

The port keeps the source and READMEs. The manifests use standalone package
metadata and pin [AT-SPI revision b2204b7](https://github.com/odilia-app/atspi/commit/b2204b720ce69fb1ee826fe803f95d9e1304531e)
for its zbus 6 support. Cargo verifies the revision on the initial fetch.
The root Cargo.lock applies to the whole application.

- The translation layer uses zbus types and derives for actions and rectangles.
- The Unix adapter uses the zbus 6 runtime, name and wire types, typed socket
  registration and the new object server return value. The obsolete internal
  executor is omitted. Repeated activation preserves registered nodes. A
  failed AT-SPI connection can be retried on the next activation.
- The Text interface advertises the four integer outputs of both bounds
  methods. Component.GetExtents continues returning one rectangle structure.

## Checks and retirement

Run `cargo build --locked` and `bash scripts/check-accesskit.sh target/debug/flow`.
The script lists its test-only system packages. It starts a private display
and session bus, inspects the running process through AT-SPI and exercises
activation, actions, signals, geometry and disconnection. It never runs a
media job.

Review upstream changes to both adapters and the pinned AT-SPI revision
during dependency updates. Cargo audit cannot review local source changes.
When compatible AccessKit releases support zbus 6, remove the root patch
and both directories, regenerate Cargo.lock, then run the dependency,
regression and AT-SPI checks. Keep the desktop feature and audit checks.
