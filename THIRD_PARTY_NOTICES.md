# Third-party notices

dcforge is licensed under the [MIT License](LICENSE). It contains and uses the work of others, which this file lists.

## Dev Containers CLI and jsonc-parser

Large parts of the source code are ported from the [Dev Containers CLI](https://github.com/devcontainers/cli), version 0.93.0, and `src/jsonc.rs` is ported from [jsonc-parser](https://github.com/microsoft/node-jsonc-parser). Files that are ported say so at the top. `assets/updateUID.Dockerfile` is an unmodified copy from the Dev Containers CLI, and `assets/testLibrary.sh` and the scripts that the program generates for Features are taken from its source code. The names and descriptions of most command line options, and many messages, are also from there.

Both have this license:

~~~~
MIT License

Copyright (c) Microsoft Corporation.

Permission is hereby granted, free of charge, to any person obtaining
a copy of this software and associated documentation files (the
'Software'), to deal in the Software without restriction, including
without limitation the rights to use, copy, modify, merge, publish,
distribute, sublicense, and/or sell copies of the Software, and to
permit persons to whom the Software is furnished to do so, subject to
the following conditions:

The above copyright notice and this permission notice shall be
included in all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED 'AS IS', WITHOUT WARRANTY OF ANY KIND,
EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.
IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY
CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT,
TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
~~~~

## musl

The programs for Linux are linked statically with [musl](https://musl.libc.org), which has this license:

~~~~
Copyright © 2005-2020 Rich Felker, et al.

Permission is hereby granted, free of charge, to any person obtaining
a copy of this software and associated documentation files (the
"Software"), to deal in the Software without restriction, including
without limitation the rights to use, copy, modify, merge, publish,
distribute, sublicense, and/or sell copies of the Software, and to
permit persons to whom the Software is furnished to do so, subject to
the following conditions:

The above copyright notice and this permission notice shall be
included in all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.
IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY
CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT,
TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
~~~~

## Rust standard library

The [Rust standard library](https://github.com/rust-lang/rust) is part of every program. It is copyright The Rust Project Contributors and licensed under the MIT License or the Apache License 2.0. The texts of both are below.

<!-- In release archives, scripts/third-party.py replaces the rest of this file with the list of crates. -->

## Rust crates

The programs also contain the Rust crates in `Cargo.lock` that they are linked with. The `THIRD_PARTY_NOTICES.md` in each release archive lists them, with their versions and license texts. `scripts/third-party.py` prints the same for the source code you have.
