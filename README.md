# Ante

[![Build Status](https://img.shields.io/endpoint.svg?url=https%3A%2F%2Factions-badge.atrox.dev%2Fjfecher%2Fante%2Fbadge&style=flat)](https://actions-badge.atrox.dev/jfecher/ante/goto)

---

Ante is a low-level functional language with:
- **Effect handlers** used to implement exceptions, stream, async, and more as normal libraries
- **Traits** which are ordinary structs of functions with a shared environment
- **Trait impls** which are normal values of a trait type
- **No global coherence** for easier extensibility, and local opt-in coherence where it matters via impl types
- **Ownership and borrowing** for efficiency
- **Safe, shared mutability** for fewer borrowing errors (although immutability is preferred)
- **Shared types** for opting out of borrowing errors when you want things to just work
- And more!

See the [website](https://antelang.org) or [language tour](https://antelang.org/docs/language/)
for more information, or try it out on the [online playground](https://antelang.org/playground/)

---

### Performance

Ante's performance is generally better than other languages with effect handlers, and
roughly on par with C++, Rust, and Zig. Just look at the benchmarks:

<p align="center">
  <a href="assets/languages.svg"><img src="assets/languages.svg" width="49%" align="top" alt="Benchmark run times for Ante, Rust, C++, Zig, OCaml and Haskell"></a>
  <a href="assets/effect-handlers.svg"><img src="assets/effect-handlers.svg" width="49%" align="top" alt="Effect handler benchmark run times for Ante, Effekt, OCaml, libmpeff and Koka"></a>
</p>

Each of the benchmarks are of idiomatic code examples rather than micro-optimized code.

---

### Community

The best place to follow ante's development is in the official discord: https://discord.gg/BN97fKnEH2.
There is also the mostly inactive subreddit at [/r/ante](https://reddit.com/r/ante) which is mainly used for questions about the language rather
than development updates. You can also feel free to file issues or ask questions on this repository.

---

### Building

Ante currently has an optional requirement of LLVM 21.1 to enable the LLVM backend. If you already have it installed with sources,
`cargo install --path .` should work directly. Otherwise, you can consider installing LLVM 21.1 through your
package manager (Linux/Mac) or build it from source via [CMake](#CMake).

Older LLVM versions are not supported.

#### Building without LLVM

If you do not have LLVM installed, you can still install the Ante compiler via `cargo install --path . --no-default-features` which
will use the C backend by default.

#### Linux and Mac

The easiest method to install LLVM 21.1 is through your package manager, making sure to install any `-dev` packages
if they are available for your distro. Once installed, if `cargo b` still cannot find the right version of LLVM, you may
need to set `LLVM_SYS_211_PREFIX` to the path LLVM was installed to:

```bash
$ LLVM_SYS_211_PREFIX=$(llvm-config --obj-root)
```

If your distro does not ship LLVM 21.1, build it from source via [CMake](#CMake) or [build ante without llvm](#building-without-llvm)

##### Nix

Ante is available in the unstable branch of the [nixpkgs repository](https://search.nixos.org/packages?channel=unstable&show=ante&type=packages&query=ante).

The project itself provides build instructions for the [Nix package manager](https://nixos.org/).
Those can be used for the most recent version of the compiler, or for working on it.

To enter the development environment, run either `nix-shell` or `nix develop` depending on whether you are using nix
with [flakes](https://wiki.nixos.org/wiki/Flakes) and [nix command](https://wiki.nixos.org/wiki/Nix_command) enabled or not.
Then you can build and run the project with `cargo` as described at the top of this section.

Beyond that, the project will also build with `nix-build` / `nix build`, meaning you can install it on your system using
the provided overlay or play around with the compiler via `nix shell github:jfecher/ante`.

#### Windows

Note: LLVM is notoriously difficult to build on Windows. Since the LLVM binaries do not ship
with the appropriate library files on Windows, you will have to build LLVM 21.1 from source via
[CMake](#CMake) if you want the LLVM backend. If you are not testing with the LLVM backend specifically,
it is recommended to [build ante without llvm](#building-without-llvm).

##### CMake

If the above steps don't work for you, you can try [building llvm from source
with cmake](https://www.llvm.org/docs/CMake.html). If you're on windows, this
requires you to have Visual Studio 2017 or later installed already.

```
$ git clone https://github.com/llvm/llvm-project --branch=release/21.x
$ mkdir llvm-build
$ cd llvm-build
$ cmake ../llvm-project/llvm
```

At this point, cmake may show an error that it failed to find z3 or the windows SDK, in
which case you may need to install them. For the windows SDK, you can install it
via the Visual Studio Installer (under **Modify -> Individual Components**). I used
version 10.0.17763.0, though it is likely newer versions will work as well. Rerun
the last cmake command to test that everything is installed right. Once this is
done, move on to compiling llvm and ante:

```
$ cmake --build .
$ cmake --build . --target install
$ cd ..
$ set LLVM_SYS_211_PREFIX=/absolute/path/to/llvm-build
$ cargo build
```
