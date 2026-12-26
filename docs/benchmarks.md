# Benchmarks

dcforge against the official Dev Containers CLI 0.93.0, both measured in the same run on the same machine.

These numbers are the time and memory of the command line programs. Creating a container or building an image takes as long as Docker needs for it, so there the difference is much smaller. The rows with a new container and [All test cases](#all-test-cases) show that.

Measured on 2026-12-25 with dcforge 0.1.0 and Node.js 22.24.0 for the official CLI.

## Linux

A virtual machine in a cloud with 4 CPUs (Intel Xeon E5-2686 v4, 2.3 GHz) and 16 GB of memory, Ubuntu 24.04, Docker 29.7.2, Compose 5.4.0 and Buildx 0.36.1. No other tests ran at the time. The program is that of the release, for x86_64 with musl.

| | Official | dcforge | Faster | Memory, official | Memory, dcforge |
|---|---|---|---|---|---|
| `--version` | 153.4 ± 2.1 ms | 0.7 ± 0.2 ms | 229x | 65 MB | 1.4 MB |
| `read-configuration`, without Docker | 200.4 ± 3.3 ms | 3.0 ± 0.3 ms | 66x | 74 MB | 3.7 MB |
| `read-configuration` | 251.3 ± 3.2 ms | 47.9 ± 1.5 ms | 5.2x | 74 MB | 28.8 MB |
| `exec true` | 549.7 ± 3.4 ms | 229.4 ± 3.6 ms | 2.4x | 67 MB | 29.0 MB |
| `up`, container is running | 536.2 ± 10.4 ms | 118.7 ± 2.3 ms | 4.5x | 77 MB | 28.9 MB |
| Compose: `read-configuration` | 229.4 ± 2.2 ms | 17.2 ± 1.0 ms | 13x | 74 MB | 28.4 MB |
| Compose: `read-configuration --include-merged-configuration` | 427.4 ± 3.9 ms | 203.0 ± 4.8 ms | 2.1x | 75 MB | 38.1 MB |
| Compose: `up`, new container | 1354.2 ± 15.7 ms | 962.1 ± 17.4 ms | 1.4x | 78 MB | 43.7 MB |
| Compose: `exec true` | 546.6 ± 5.0 ms | 231.6 ± 8.3 ms | 2.4x | 67 MB | 29.0 MB |
| Compose: `up`, container is running | 671.7 ± 3.5 ms | 294.6 ± 2.8 ms | 2.3x | 78 MB | 38.1 MB |

## macOS

A Mac with M1 Pro and 16 GB of memory, macOS 15.7, and Docker 29.5.2 in colima with 6 CPUs and 10 GB. It is a computer in normal use, so the times vary more.

| | Official | dcforge | Faster | Memory, official | Memory, dcforge |
|---|---|---|---|---|---|
| `--version` | 94.1 ± 3.1 ms | 2.1 ± 0.2 ms | 44x | 65 MB | 1.7 MB |
| `read-configuration`, without Docker | 229.2 ± 18.9 ms | 18.4 ± 0.9 ms | 12x | 73 MB | 3.3 MB |
| `read-configuration` | 329.3 ± 44.0 ms | 61.2 ± 11.0 ms | 5.4x | 73 MB | 24.9 MB |
| `exec true` | 823.4 ± 47.0 ms | 233.5 ± 26.1 ms | 3.5x | 71 MB | 25.2 MB |
| `up`, container is running | 765.0 ± 55.5 ms | 128.7 ± 16.0 ms | 5.9x | 79 MB | 25.1 MB |
| Compose: `read-configuration` | 228.5 ± 13.9 ms | 21.0 ± 6.2 ms | 11x | 71 MB | 25.0 MB |
| Compose: `read-configuration --include-merged-configuration` | 455.4 ± 12.5 ms | 158.2 ± 4.6 ms | 2.9x | 74 MB | 33.8 MB |
| Compose: `up`, new container | 1612.1 ± 174.8 ms | 791.5 ± 237.1 ms | 2.0x | 78 MB | 36.5 MB |
| Compose: `exec true` | 744.6 ± 139.0 ms | 188.7 ± 18.0 ms | 3.9x | 66 MB | 25.3 MB |
| Compose: `up`, container is running | 802.3 ± 45.1 ms | 265.5 ± 25.3 ms | 3.0x | 78 MB | 33.6 MB |

## All test cases

The 222 cases of `tests/compat/compare.py` run many different commands, most of them with new containers and some with image builds. This is the sum of the times of all commands, and other cases ran at the same time:

| | Official | dcforge |
|---|---|---|
| Linux, 6 cases at a time | 1798 s | 1411 s |
| macOS, 3 cases at a time | 1087 s | 580 s |

So for whole builds and new containers expect dcforge to be a few hundred milliseconds faster per command, and not many times faster.

## Reproduce

You need Docker with Compose, [hyperfine](https://github.com/sharkdp/hyperfine), Python 3, Node.js 22, and on Linux GNU time as `/usr/bin/time`.

```sh
npm install --prefix /tmp/official @devcontainers/cli@0.93.0
cargo build --release
tests/bench.sh /tmp/official/node_modules/.bin/devcontainer target/release/devcontainer
```

- Time is the mean ± standard deviation of hyperfine, after 3 runs to warm up: 30 runs, 15 for `exec` and the merged configuration, and 10 for `up`.
- Memory is the maximum resident set size of the largest process, the median of 5 runs. With Docker that is often the `docker` client or its Compose plugin, not dcforge.
- "Without Docker" uses `true` in place of `docker`, which shows the time of the program itself.
- The containers use `alpine:3.20` without Features.
- `node` needs some of the time of the official CLI only to start. Another version of Node.js can give other results.
