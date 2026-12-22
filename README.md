# Profluens

A lightweight, general purpose data and multimedia streaming and processing graph framework, built for performance and predictable latency.

## Building

```sh
git submodule update --init --depth 1
nix develop
cargo check --workspace --all-targets
cargo nextest run --cargo-profile fasttest
```

`profluens-libdav1d-sys` (behind `profluens-av1`) builds dav1d 1.5.4, `profluens-libav-sys` (behind `profluens-libav`) the FFmpeg 9.0.2 decoders it uses, `profluens-libflac-sys` (behind `profluens-libflac`) libFLAC and `profluens-libopus-sys` (behind `profluens-opus`) libopus 1.6.1, each from its git submodule under `sys/`, statically linked. They need `meson`, `ninja`, a C compiler and `nasm` on the path, which the `nix develop` shell has.

## Releases

Each profluens crate has its own version and is released when it changed. A few crates use `#[doc(hidden)]` items of a sibling in a normal build, such as `profluens-tags` with `profluens_probe::parts` and `profluens-text` with `profluens_subparse::pod`. Hidden items are outside semver, so these edges name the exact version (`version = "=0.2.0"` beside the `path`) and a release of the one named bumps and releases the other too.

## License

The profluens code is MIT, see [LICENSE](LICENSE), apart from `profluens-subparse`, which is LGPL-2.1-or-later because its parsers are ports of the GStreamer subparse elements, see [plugins/subparse/LICENSE](plugins/subparse/LICENSE). Some crates build or carry third-party code under its own license:

| crate | third-party code | license | text |
|---|---|---|---|
| `profluens-libav-sys` | FFmpeg 9.0.2, `sys/libav-sys/ffmpeg` and the configure output in `sys/libav-sys/config` | LGPL-2.1-or-later | `ffmpeg/COPYING.LGPLv2.1` |
| `profluens-libdav1d-sys` | dav1d 1.5.4, `sys/libdav1d-sys/dav1d` | BSD-2-Clause | `dav1d/COPYING` |
| `profluens-libflac-sys` | libFLAC, `sys/libflac-sys/flac` (the library only, not the tools) | BSD-3-Clause | `flac/COPYING.Xiph` |
| `profluens-libopus-sys` | libopus 1.6.1, `sys/libopus-sys/opus` | BSD-3-Clause | `opus/COPYING` |
| `profluens-text` | glyph atlas made from JetBrains Mono | OFL-1.1 | `plugins/text/src/FONT_LICENSE.txt` |

FFmpeg is configured LGPL only: no `--enable-gpl`, `--enable-version3` or `--enable-nonfree`, and every external library off. It is linked statically, so a program that ships `profluens-libav` must let its users relink against a modified FFmpeg (LGPL 2.1 section 6). Programs that ship the BSD libraries must carry their copyright notices. `profluens-vaapi` links libva (MIT) dynamically.

Reference material under `spec/` and `specs/` directories, and the WebVTT corpus in `plugins/subparse/tests/corpus`, keep their own licenses next to the files: BSD-3-Clause for the Monkey's Audio, WavPack, libmpc, Speex and web-platform-tests files, and the IETF Trust terms for the RFC texts.
