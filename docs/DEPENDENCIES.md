# What Asta depends on

Asta has 49 third-party components and fetches nothing from a language
registry. Its own programs are Rust and depend only on the standard library.

| | Count | What |
| --- | --- | --- |
| Upstream source packages in the seed (`/usr`) | 47 | the toolchain (GCC, binutils, musl, Rust...), shell and core tools, git, curl, OpenSSH, OpenSSL, Mbed TLS, perl, filesystem tools, Wi-Fi, time zones, CA certificates, fonts: listed in `seed/sources.txt` |
| The Linux kernel | 1 | pinned in `src/boot/versions.env` |
| Vendored source | 0 | none |
| Packages from crates.io, PyPI, npm or any other registry | 0 | `src/Cargo.lock` lists only Asta's own 17 packages, and nothing in the seed fetches any. The Rust standard library has a few crates of its own; they come inside the Rust toolchain's release |

Every component is pinned to a version and a SHA-256, checked before anything is
unpacked. Everything is built from source except the Rust toolchain, which is
the Rust project's own prebuilt release, pinned by hash like the rest. The
licences are in [THIRD_PARTY.md](../THIRD_PARTY.md).

A pinned hash means every build uses exactly the files fetched when the pin was
made. Where upstream signs its releases, `seed/fetch.sh` also checks that
signature against the signer's key in `seed/keys`: 43 of the 47 seed sources,
each of bash's 20 official patches, and the kernel. The other four publish no
signature and rest on their hash alone: Mbed TLS, perl, the DejaVu fonts and
the CA bundle.

A signature only helps if the key really is the project's. Of the 39 keys, 27
have a fingerprint published by the project or its host, 10 were found only on a
weaker source, and 2 (dosfstools, elfutils) could not be confirmed at all.
`seed/keys/README` lists each one.

A good signature shows the file is the one upstream released. It doesn't show
the release was free of flaws, and the builds haven't been shown to be
reproducible bit for bit.

All of this is about the system itself, which has no packages. Software you
add from a distribution is a different matter: a world (`asta-world`) installs
Alpine's or Debian's packages with their own package manager, checked by that
distribution's signatures and not by hashes pinned here. Only the root image a
world starts from is pinned. A Firefox world is about a gigabyte and several
hundred packages. What Asta does about them is keep them in a box beside the
system: a world has its own namespaces, reaches the network only over HTTPS to
public sites, gets the display socket and nothing else of the screen, and runs
its GUI programs as an ordinary user. A world's desktop that is made to own the
screen is the exception, and is trusted as much as Asta itself.

What a running VM depends on:

- To boot and run, nothing outside its own disk. The host needs a hypervisor
  with UEFI firmware, such as QEMU/KVM with OVMF under virt-manager.
- Downloaded when first used, each pinned by SHA-256:
  - one coding agent from its vendor, chosen at first boot (or none);
  - an Alpine or Debian root filesystem, if you create a world.
- Online services: the coding agent's own provider. Optionally OpenRouter for
  the rescue agent and the boot chat, and GitHub for `asta upgrade` and
  `asta remote`. kernel.org, the first time Asta rebuilds its own kernel.

[Back to the README](../README.md)
