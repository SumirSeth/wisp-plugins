# The Wisp plugin protocol

How Wisp and a process plugin talk to each other, version 0.1. If you write your plugin in Rust, [`wisp-plugin-api`](https://github.com/SumirSeth/wisp/tree/feat/plugins/crates/wisp-plugin-api) has these messages and [`wisp-plugin-pipe`](crates/wisp-plugin-pipe) has the pipe, so start with [BUILDING.md](BUILDING.md) instead.

## Lifecycle and limits

Wisp looks for enabled packages by ID on a worker. With no plugins enabled, the dock host does no plugin directory I/O and creates no plugin process, pipe, thread or timer. When the dock is disabled, its plugin host stops.

The host creates a byte-mode named pipe and starts the executable in its package folder with `--pipe <name>`. The pipe accepts a local connection from the current user and verifies the connected process ID. The child starts inside a job that permits one process, limits its committed memory to 128 MiB, and kills it when Wisp closes the job. A plugin runs with the user's privileges. Install packages from publishers you trust.

Wisp allows five seconds for startup, handshake and the first view, and two seconds for each action response. A deadline, broken connection, or invalid message clears the view and ends the process. Wisp retries with a delay that doubles from one second up to one minute and resets after a session lasting one minute. A missing or invalid package can be retried on config reload or restart. An idle connection has no heartbeat or polling timer. If a companion hangs while idle, the next request exposes the hang and starts its deadline.

Each contribution has a latest-value mailbox. Its first update posts a window message and further updates replace the pending value until the UI consumes it. The host permits a burst of 16 view updates and refills that allowance at 32 per second. It also permits a burst of 64 messages of any kind and refills that at 256 per second. A plugin that exceeds either limit is disconnected and restarted. A worker retains the newest queued shortcut while a request is outstanding. It sends the shortcut as soon as the connection is ready for another request, including after a restart. Other actions can be dropped while a request is pending. A stale menu or click request is discarded. Wisp does no plugin I/O on the UI thread or keyboard hook thread.

## Wire format

The pipe carries one frame at a time. A frame starts with a four-byte unsigned little-endian payload length. Valid payloads are 2 to 23,598 bytes. Receivers check the length before reading the body. The first payload byte is the wire version, which is `1` for API 0.1. The second byte is the route. Integer fields are little-endian and unsigned unless specified. Fields occur in the listed order, with no padding. Wisp skips unrecognized route tags after validating the frame length and API version. The remaining bytes of an unknown route are opaque. For known routes, Wisp rejects invalid field tags, missing fields and trailing bytes.

| Route byte | Direction | Fields after the route byte |
| --- | --- | --- |
| 1, initialize | Wisp to companion | Request ID (u64, always 1), plugin ID (text, max 48 bytes) |
| 2, initialized | Companion to Wisp | Request ID (u64) |
| 3, dock view | Companion to Wisp | Section index (byte), view revision (u64), optional view |
| 4, activate | Wisp to companion | Section index (byte), request ID (u64), view revision (u64), action (u16) |
| 5, activated | Companion to Wisp | Section index (byte), request ID (u64), accepted (byte) |
| 6, settings | Wisp to companion | Entry count (byte, max 12), then key and value for each entry |
| 7, scroll | Wisp to companion | Activate fields followed by nonzero signed wheel notches (i16) |
| 8, attention | Companion to Wisp | Section index (byte), active (boolean) |
| 9, environment | Wisp to companion | Dark mode (boolean), RGB accent, dock edge (byte), DPI (u16), language (text), reduced motion (boolean) |
| 10, register icon | Companion to Wisp | Icon ID (u16), format (byte), side (byte), mask or RGBA pixels |
| 11, shortcut | Wisp to companion | Request ID (u64), manifest shortcut index (byte) |
| 12, shortcut done | Companion to Wisp | Request ID (u64) |
| 13, tile view | Companion to Wisp | Tile index (byte), revision (u64), optional tile |
| 14, tile activate | Wisp to companion | Tile index (byte), request ID (u64), revision (u64), action (u16) |
| 15, tile activated | Companion to Wisp | Tile index (byte), request ID (u64), accepted (boolean) |
| 16, notify | Companion to Wisp | Title (text), body (text), optional action (u16) |
| 17, query | Wisp to companion | Query ID (u64), query (text) |
| 18, results | Companion to Wisp | Query ID (u64), done (boolean), item count (byte), items |
| 19, open result | Wisp to companion | Query ID (u64), action (u16). Replied to with Activated for the first section. |
| 20, clock view | Companion to Wisp | Revision (u64), face presence (byte), face if present |
| 21, clock activate | Wisp to companion | Request ID (u64), input tag (byte). Tag 0 is click, tag 1 is scroll followed by nonzero i16 notches. |
| 22, clock activated | Companion to Wisp | Request ID (u64), accepted (byte) |
| 23, notification activate | Wisp to companion | Request ID (u64), notification action (u16) |
| 24, notification activated | Companion to Wisp | Request ID (u64), accepted (boolean) |

Each optional field starts with a presence byte. A notification action belongs to the notification and works without a tile.

A clock face carries optional time text (up to 8 UTF-8 bytes), optional caption
(up to 16 bytes), optional progress (u16, 0 to 1000), then an attention boolean.
Each optional field begins with a presence byte. Omitted text falls back to the
system time or date. The bottom dock shows the progress line in place of the
date or caption. A side dock keeps just the first line.

A text field is a u16 byte length followed by UTF-8. Length zero and Unicode control characters are invalid. A boolean or presence byte must be 0 or 1. Request IDs and revisions are nonzero. A companion replies to `initialize` before publishing its first view, even if that view is empty. Revisions increase within a connection. Each reply echoes its request ID. If an action fails or is stale, the companion can reply with `accepted = 0`.

A settings key uses the text format and the manifest's key rules. Each value starts with a tag byte. Tag 0 carries a boolean byte, tag 1 a signed 64-bit integer, and tag 2 a u16 byte length and 0 to 256 UTF-8 bytes. Choice and text both use tag 2. Sliders use tag 1. Color, path and secret use tags 3, 4 and 5 respectively and carry the same length-prefixed string as tag 2. Duplicate keys are rejected.

The codec uses fixed-capacity values and caller-owned buffers. It has no runtime dependencies and is usable from a Rust `no_std` program. Known messages have one encoding each. Lists have fixed maximum counts and nesting depth. All strings, collections and images have fixed size limits.

## Dock section

A present view carries these fields in order.

1. Tooltip text, up to 384 bytes.
2. Card presence byte, 0 or 1. A card is a title of up to 128 bytes, then a presence byte and an optional second line of up to 128 bytes, a presence byte and an optional app ID of up to 256 bytes, a presence byte and an optional image, and an action. An image is one byte for its side, from 1 to 64 pixels, then that many rows of RGB bytes. It is opaque. An optional icon precedes the action, and an optional scroll action follows it.
3. One-byte button count, up to 6. Zero buttons requires a card.
4. The buttons, in dock order. Each carries an icon, an optional action, an optional scroll action and an optional badge. Icon tags are 0 Music, 1 Play, 2 Pause, 3 App (text), 4 Previous, 5 Next, 6 Timer, 7 Label (text), 8 Custom (u16), 9 CustomAccent (u16), 10 Game and 11 Note. Hover rows use the same icon tags.
5. One-byte menu item count, from 0 to 16.
6. The menu items, in display order. A byte distinguishes separators from items. Each item carries a label of up to 80 bytes, an optional icon, an action, a checked flag and a disabled flag.
7. An optional hover card and an optional section badge.

An action byte of 0 means no action on a card or button. Byte 1 opens Wisp's Now surface. Byte 2 carries a u16 command number to send back through the activate route. Wisp determines the placement, color, hit rectangles and tooltips for each button and draws the menu. The card comes first: the image with rounded corners, the title, and the second line in a quieter color, cut short with an ellipsis. Its width is fixed, so the dock does not move when the text changes. Without an image the card shows the app icon, then a note. On a side dock only the image fits, and the buttons run down the dock. A view with presence 0 hides the section. When space is tight, Wisp gives room to its built-in controls and one app before placing optional sections.

The media companion reads the current Windows media session. It listens for changes to the current session, media properties and playback state. When a session is playing or paused, it shows a card with the album art, title and artist, then previous, play/pause and next buttons. Previous and next appear when the app allows them. The card opens Now. The right-click menu shows the available previous and next commands and Open Now.

## State machines and checks

Wisp starts each attempt with a fresh generation and a startup deadline. After the pipe connects, Wisp sends initialize and waits for initialized and the first view before accepting clicks. In the ready state it accepts newer views and at most one action request at a time. A matching response resolves the request once. Deadline expiry, disable and pipe failure close the attempt and resolve any pending request as timed out or canceled. A worker cancels pending pipe I/O, waits for Windows to release its I/O buffers, closes the job and joins the pipe reader before restarting. The dock discards stale generations and stops accepting updates when a worker is disabled.

The companion waits for initialize, verifies the ID and version, and replies only after it can provide a view. It accepts increasing request IDs, checks every action against the revision and view it published, and gives each accepted request one reply or terminal outcome. It closes when the pipe disconnects or a deadline fails. Both endpoint state machines live in the shared crate. The Windows transport assigns generations and supplies monotonic times to the host state machine.

Kani proves the critical parts for every input: all four-byte header values, text validation for all two-byte values, round trips of the fixed-size routes across all valid numeric fields, and the lifecycle rules for generations, revisions, request dispositions and the companion's duplicate and deadline checks. Each proof finishes in seconds. Frames that carry text, such as initialize and dock views, are checked by tests instead: proptest exercises all routes and bounded view sizes, including Unicode labels. The maximum-view test encodes the exact largest legal frame. The Linux workflow also runs a cargo-fuzz target that requires every accepted frame to encode to the original bytes. The allocation bound follows from the fixed buffer and inline types, with no allocator in the crate.

Stateright explores two generations, one action per generation and two queued messages in each direction. It uses the production endpoint state machines with modeled OS resources. The model checks stale delivery, disable and teardown, response, timeout and cancel dispositions, and queue capacity. It also checks that a healthy boot reaches ready when protocol events run before the deadline, and that startup and action hangs reach cleanup when deadlines fire.

Windows tests cover the actual pipe, job and cancellation behavior using an isolated fixture. The soak repeats 240 crash, restart and disable cycles and tests a companion that stays alive without answering. It counts child processes, plugin worker and pipe-reader threads, handles and private bytes after each batch. Plugin threads and transport-owned handles must reach zero. The total process handle count allows two handles of variation from the Windows runtime, and the private byte check allows up to 2 MiB of allocator retention. A separate media test checks play and pause with a muted fixture session.
