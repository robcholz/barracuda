---
name: fully-customize
description: Shape a Barracuda product firmware to one chip, resource budget, and job — pick or create the Platform and Board, choose the narrowest profile, trim or add Plugins, and prove the firmware and its resources fit the device.
---

# Fully Customize

[Custom firmware](../../../docs/develop/custom-firmware.mdx) is the goal and
[Board profiles](../../../docs/boards/profiles.mdx) the main lever. This skill
composes `create-platform`, `create-board`, and `create-plugin`; follow each of
them when its step needs it.

## 1. Write down the target

Before changing anything, state:

- the chip, flash size, and whether the module has PSRAM;
- the devices on the product (screen, buttons, sensors, audio, storage);
- the job: what the device must do, and what it never needs (Wi-Fi, the
  Agent, message gateways, Lua, a screen);
- any hard budget the builder gave (flash, RAM, boot time).

Turn the job into a list of capabilities. Every later choice is checked
against that list: a Plugin that serves none of it does not ship.

## 2. Platform and Board

- Find the Platform whose `selection.board-chips` in
  `platforms/*/platform.yml` lists the chip. If none does, use
  `create-platform` first.
- If `boards/configs/` already has a bundle for this exact product, start from
  it. Otherwise add one with `create-board`. Never change another product's
  bundle to fit this one; two products are two bundles.

## 3. Profile

Pick the narrowest profile that covers the capability list (table in
[Board profiles](../../../docs/boards/profiles.mdx#the-profiles)), and check
[Fitting the flash](../../../docs/boards/profiles.mdx#fitting-the-flash) for
what fits the chip and flash size. Prefer a lower profile plus a few enabled
Plugins over a higher profile with many disabled ones. Add a profile under
`boards/profiles/` only when several products share the same layer.

## 4. Plugin set

All Plugin choices live in the Board's `board.yml`:

```yaml
profile: connected
plugins:
  camera:
    enabled: false        # not part of the job
  imessage-inkbox:
    enabled: true         # the one channel this product uses
  imessage-gateway:
    receive-slots: 1      # a Plugin setting that sizes its buffers
```

- `cargo plugin info <id>` shows a Plugin's dependencies and what requires it;
  `cargo plugin select` toggles Plugins interactively. Enabling a Plugin brings
  its dependencies. Disabling a dependency of an enabled Plugin, or enabling a
  Plugin whose required peripheral slot the Board cannot fill, fails; disable
  the dependent too or pick a lower profile.
- Trim a heavy Plugin with the settings its `plugin.toml` declares first.
  When no setting is enough, change the Plugin itself with `create-plugin`
  so every Board benefits; never fork a Plugin for one Board.
- A missing capability is a new Plugin, written with `create-plugin` and
  enabled in this `board.yml`. Missing hardware support is a peripheral
  implementation, added as `create-board` describes.

## 5. Prove it fits

```bash
cargo board sync
cargo board sync --check
cargo plugin sync --check
cargo board select <board-id>
cargo clippy
cargo build --release
cargo image firmware    # fails when the firmware does not fit the app slot
cargo image build       # the resource image for the Board's `resources` region
```

- **Flash:** `cargo image firmware` must succeed. On the ESP32 the firmware
  also has to fit the chip's 3 MiB and 192 KiB code window. When it does not
  fit, drop Plugins, choose a lower profile, or give the app slot more of the
  flash in the native layout, taking it from `resources` only if
  `cargo image build` still succeeds.
- **Resources:** `cargo image build` must succeed for the Board. Fonts are
  most of the resource image; a product without a screen should not enable the
  `ui` layer.
- **RAM:** run the firmware on the hardware (`cargo image deploy`, then
  `cargo run`) and exercise each capability on the list. An out-of-memory
  failure means trimming further; large buffers belong in bulk memory as
  [Platform architecture](../../../docs/architecture/platform-architecture.mdx)
  requires, not in the ordinary heap.

Select `local-linux` again before host tests. Use focused checks only; CI
builds every Board.

## 6. Report

Give the builder:

- the Board, its Platform, and its profile;
- the Plugins enabled or disabled relative to the profile, and the settings
  changed, each with the capability or budget that justifies it;
- the firmware size against the app slot, and whether the resource image
  built;
- what was not verified on hardware.

If the Board is new, its docs pages, website entry, and Board counts follow
`create-board`; list the Plugin settings on its page.
