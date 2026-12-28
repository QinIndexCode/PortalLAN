# PortalLAN Design System v2 (Unified Desktop + Mobile)

Architectural monochrome tool aesthetic — warm limestone alabaster light, matte obsidian dark, `1px` crisp hairline dividers, zero colored button blocks, zero neon/glow/shadows.

## Color Tokens
| Token | Light (Warm Alabaster) | Dark (Matte Obsidian) |
| :--- | :--- | :--- |
| `canvas` | `#F4F3EF` | `#0E0E10` |
| `surface` | `#FCFBF9` | `#151518` |
| `tint` | `#ECEAE4` | `#1E1E22` |
| `border` | `#E3E0D8` | `#252529` |
| `borderStrong` | `#CFCBC0` | `#35353B` |
| `inkPrimary` | `#161618` | `#ECEBE6` |
| `inkSecondary` | `#5C5A55` | `#9A9891` |
| `inkTertiary` | `#8C8982` | `#686661` |
| `accent` (primary action) | `#1A1A1D` (ink `#FCFBF9`) | `#ECEBE6` (ink `#111113`) |
| `ledOnline` | `#2E855A` | `#48A878` |
| `ledMcp` | `#B8741E` | `#D4943A` |
| `ledOffline` | `#A8A49B` | `#525257` |
| `ledError` | `#B83B3B` | `#D46060` |

## Shared Geometry & Layout
- Card radius: `12px` / `12.dp` (solid `1px` border — no dashed frames).
- Button radius: `8px` / `8.dp`; Header icon button: `32px` / `32.dp` (2 quiet icons only: Theme, Settings).
- Shared header: `PortalMark` interlocking dual-frame logo (`32px`) + `PortalLAN` + `● F811-399D · :41900`.
- Shared labeled action bar directly beneath header.
- Shared typography: sans-serif for Chinese prose & UI descriptions; `monospace` (`tabular-nums`) strictly for fingerprints, ports, IPs, sizes, speeds, ETAs, countdowns, timestamps, `MCP` tags, and system identifiers.
