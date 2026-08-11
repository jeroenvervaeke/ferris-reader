# Ferris Reader Interface System

## Direction and feel

- Calm, dense, utilitarian reading tool for a monochrome e-ink display.
- Favor stable meaning, legibility, and low-refresh interaction over decoration.
- The current book or selected title is the focal point; metadata and status are secondary.

## Foundation

- Palette: black and white only. Selection uses a black rounded highlight with white content.
- Depth: rules, outlines, and inverse selection; no shadows or decorative layers.
- Spacing base: 4 logical pixels. Shared screen metrics remain the source of truth: 24 px side margin, 28 px content top, 110 px list top, 40 px standard row, 52 px Recent Books row.
- Radius: 6 px for row highlights and sheet tabs. Header rule: 3 px.
- Typography is role-based: `Title` 40 px line advance, `Body` 28 px, `Small` 20 px. Do not choose raw font sizes at call sites.
- E-ink screens repaint only when visible state changes; repeated unchanged ticks produce no refresh.

## Progress semantics

- Reading progress is stable user state: show `{N}%` with the existing right-aligned meter.
- Decode progress is transient system state: while below 100%, temporarily show `Decoding {N}%` in that same meter and update it as persisted work advances.
- At decode completion, hand the meter back to reading progress. Never present `Decoded 100%` as the user's reading position.
- A legacy bookmark with a saved position but no saved percentage may derive reading progress from a valid completed cache without opening or paginating the book. If that evidence is unavailable, omit the value instead of fabricating one.
- Background decoding advances to the next pending recent book, and Recent Books repaints when the visible status changes.

## Recent Books row

- Title: left-aligned `Body`; author: left-aligned `Small` on the second line.
- Progress label: right-aligned `Small`; meter: 88 x 6 px beneath it.
- Row height: 52 px; inner inset: 4 px; reserve 24 px between text and right-side status.
- Selected row: inverse black highlight with 6 px radius; keep the title primary and path/footer tertiary.
