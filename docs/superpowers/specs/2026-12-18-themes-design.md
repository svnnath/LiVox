# Color themes

## Intent

The owner wants LiVox to offer a choice of color theme in Settings: four palettes they designed
(Vice City, Vice City Light, Modern Dark, Modern Light). Only colors change; layout, sizes and the
video in the preview do not. This is a first, contained piece of the deferred UI redesign.

## Decisions (owner)

- Four themes, exactly the owner's palettes. The current charcoal "Control Room" palette is
  **replaced**, not kept as an option.
- A **Theme** row in Settings › General, under Language.

## Decisions (mine, stated to the owner)

- Default: **Modern Dark** (closest to today's look). Older settings files load as Modern Dark.
- Applied when Settings' OK is pressed, without a restart; saved in `settings.json` as `theme`.
- No "follow Windows" option.
- Theme names are proper names and are not translated; only the "Theme" label is.

## Mapping from the owner's tokens

| LiVox role | Token |
|---|---|
| VOID (behind the preview) | `background` |
| BASE (fields, menu and status bar) | `background` |
| SURFACE (dock and dialog body) | `surface` |
| RAISED (headers, buttons) | `surface-secondary` |
| OVERLAY (hover) | `surface-hover` |
| HAIRLINE / HAIRLINE_STRONG | `border` / `border-active` |
| TEXT / TEXT_SECONDARY / TEXT_FAINT | `text-primary` / `text-secondary` / `text-muted` |
| PRIMARY_FILL / PRIMARY_HOVER | `primary` / `primary-hover` |
| ACCENT | `primary` |
| ACCENT_BRIGHT (links, badges) | `primary-muted` on dark, `primary-hover` on light |
| ACCENT_WASH, SELECTED | `primary` blended into `surface` (dark), `primary-light` or a blend (light) |

Unused: `secondary*`, `toggle-active`, `selection`, `focus-ring` (no matching LiVox element).

Derived per theme:

- **ON_FILL** (text on the primary button): white where it reaches 4.5:1 on `primary`, otherwise
  the theme's dark text. The Vice City pinks take dark text (white on `#F888E8` is about 2:1).
- **Status colors** (LIVE/REC red, amber for Stalled/Reconnecting, green for healthy): today's on
  the dark themes; deeper shades on the light themes so they read at 4.5:1 on white. Their meaning
  never changes between themes.
- Light themes use egui's light base visuals and lighter shadows.

## Non-goals

Layout, spacing, fonts, the logo, any per-element customization, user-defined themes.
