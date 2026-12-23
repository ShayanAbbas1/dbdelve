# AccessKit macOS adapter

This is the macOS adapter for [AccessKit](https://accesskit.dev/). It exposes an AccessKit accessibility tree through the Cocoa `NSAccessibility` protocol.

## Known issues

- The selected state of ListBox items is not reported ([#520](https://github.com/AccessKit/accesskit/issues/520))

## dbdelve patch for #247

This is the source of `accesskit_macos` 0.26.3 from crates.io with
`src/subclass.rs` and `tests/integration/` from 0.27.2
([AccessKit#835](https://github.com/AccessKit/accesskit/pull/835)).
The adapter must leave AppKit's observing subclass in place when a window
closes, or Touch Bar cleanup can fail while removing the `nextResponder`
observer. GPUI 0.3.9 requires the 0.26 adapter and AccessKit 0.24.

The integration harness runs the eight upstream cases directly on the main
thread to avoid a dependency on libtest-mimic. Run them from the repository
root on macOS with `cargo test --locked -p accesskit_macos --test integration`.

Remove this directory and the Cargo patch once GPUI resolves an adapter
with the fix (0.27.2 or later).
