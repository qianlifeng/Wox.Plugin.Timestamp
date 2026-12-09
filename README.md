# Wox.Plugin.Timestamp

Wox WASM plugin (Rust) to convert between Unix timestamps and datetimes.

## Usage

- `tt` / `tt now` - current Unix timestamp (s / ms), local time, UTC and ISO 8601
- `tt 1241189852` - timestamp -> local / UTC / ISO (seconds, ms, us and ns are auto-detected by magnitude)
- `tt 2009-05-01 14:57:32` - datetime -> Unix s / ms, local, UTC, ISO

Accepted datetimes: `YYYY-MM-DD[ HH:MM[:SS[.f]]]`, `/` and `.` separators, `YYYY-MM-DD-HH-MM-SS`,
ISO 8601 (`T`, `Z`, `+08:00`), and Chinese `2009年5月1日 14:57:32`. Every row shows a relative time
(en/zh) and Enter copies the value.

## Time zone

WASM has no time zone database. The local UTC offset is taken from the **Local UTC offset** setting
(`+08:00`, `-5`, `UTC+8`), then the `TZ` environment variable if it has that form, otherwise **UTC**.
Set the setting once to get correct local times.

## Build

```
make test      # cargo test
make package   # wox.plugin.timestamp.wox
```
