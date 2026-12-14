# Rust 1.100 compatibility

These sources come from the published `screenshots 0.8.10` crate.
Upstream commit: `85fcbf132bda5c6102c55b5856e12512725fcdad` in
<https://github.com/nashaofu/xcap/tree/screenshots>.
The upstream Apache-2.0 license, package metadata and platform sources remain intact.

The only code changes specify the unit return type for two Wayland DBus calls.
This preserves the previous type inference when Rust 1.100 changes never-type fallback.
Remove the path override when a compatible upstream release fixes these calls,
or when the application moves to the maintained capture backend.

The CI image installs tools only. CI and release builds use the repository checkout,
which includes this patch. No external Cargo registry sources are changed.
