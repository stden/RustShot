# Rust 1.100 compatibility

These sources come from the published `screenshots 0.8.10` crate.
Upstream commit: `85fcbf132bda5c6102c55b5856e12512725fcdad` in
<https://github.com/nashaofu/xcap/tree/screenshots>.
The upstream Apache-2.0 license, package metadata and platform sources remain intact.

The code changes keep this checkout compiling with current dependencies:

- Two Wayland DBus calls name the unit return type so Rust 1.100 never-type
  fallback still compiles.
- `Screen` is `Clone` because `display-info` 0.5's `DisplayInfo` is no longer `Copy`.
- Windows capture uses the native `HMONITOR` from `DisplayInfo::raw_handle`.
  The display ID in `display-info` 0.5 no longer matches a device-name hash.
- The wlroots fallback uses `libwayshot` 0.10's `LogicalRegion` and converts the
  returned `DynamicImage` to `RgbaImage`. Default features stay off so the
  fallback does not link libgbm.

Remove the path override when a compatible upstream release includes these fixes,
or when the application moves to the maintained capture backend.

The CI image installs tools only. CI and release builds use the repository checkout,
which includes this patch. No external Cargo registry sources are changed.
