# Changelog: lego-chess

One heading per version, newest first. What each part of a title's version means is in
[ADR-0007](../../docs/adr/0007-every-crate-carries-its-own-version.md).

## 0.1.0 — 2026-10-21

Initializes `Title::default_guest_args` (`""`) for `core` 2.0.0 (#447). Strictly outside guest state; no route moved.

Takes `lego-legacy-core` `=2.0.0` (#407): folds `name`, `bank` (`&GM16`, defined here and re-exported by `crates/catalog`), `image`, `red_book`, and `guide` inline onto `LEGO_CHESS`, drops the standalone `GUIDE` constant and `core::roster` import, and calls `run::main(&LEGO_CHESS)` / `ControlRig::in_process(&LEGO_CHESS, ...)`. Strictly outside guest state; no route moved.

Migrates `tests/cursor_alignment.rs` onto `lego_legacy_core::testkit::spectator` (`ControlRig::in_process`, draining `SpectatorClient`, `crosshair_center`, `count_diff_pixels`), deleting duplicated PNG decoding, crosshair detection, HTTP/1.1, and RFC 6455 WS v2 / XOR-RLE boilerplate while preserving every New Player, Throne Room, Quick Game, 3D/2D board, `1. e2-e4` `/watch` `click_poll`, and `#235` `Tab` re-sync assertion (#411). Strictly outside guest state; no route moved.

Adds a deterministic Quick Game Victory vs Computer AI playability route on the Pirates 3D theme (`titles/lego-chess/routes/pirates-vs-ai-checkmate.route`, #303, #304) with zero emulator walls: boots from a fresh `--data-root`, registers `Ada`, selects Pirates via Choose Theme `(320, 65)` while keeping Black as the Oxford Softworks Computer AI (default difficulty `25`, matched Blue Soldiers vs Red Pirates sets, capture cartoons on), loads `PIRATES.RES`, `staunton\ptune.mid`, `Advisors\admiral.avi`, and `Advisors\pirate.avi`, plays 26 legal moves (51 plies, 9 captures unlocking 6 distinct 3D Pirate capture cartoons in `prof1.lcp`) through to `26. Qc6xa8#` (`"Checkmate! Congratulations, you win!"`), returns to the Throne Room via `(320, 232)`, and exits 0 cleanly at cursor `57,479,034,089` after `18,861` flips (`500,683` declared ms). Adds regression and side-by-side `assert_same_machine` determinism tests in `titles/lego-chess/tests/lego_chess.rs` (`a_quick_game_against_the_computer_in_pirates_theme_reaches_checkmate`, `the_pirates_vs_ai_checkmate_route_replays_to_the_same_machine_every_time`) verifying non-uniform pinned frames, audio loudness & bit-exact mix replay, 82 ACM streams, 3 MIDI opens, and `prof1.lcp` scrapbook unlocks. Headless `--fps-report` over active 3D gameplay (`555..18800`, 18,245 flips) on Apple Silicon: `pace=3.49x`, `host_fps=135.2`, `guest_fps=38.8`, `throughput=396.7 MIPS`, `p50=6.74ms`, `p95=12.74ms`, `p99=14.74ms`, `max=137.47ms`, `underruns=none`.

Re-pins LEGO Chess `intro`'s memory digest for core #385's DirectSound buffer reclamation (`titles/lego-chess/tests/lego_chess.rs`): every flip cursor, presented frame hash, audio mix hash, handoff flip, declared duration, and save byte stays bit-exact, while pooling freed intro movie DirectSound buffers lowers the guest heap extent hashed into `intro`'s `state_digest()`.

Re-pins LEGO Chess route cursor expectations for core #373's truthful D3D triangle alpha/transparency caps (`titles/lego-chess/tests/lego_chess.rs`): every presented frame hash, audio mix hash, handoff flip, flip count, declared duration, and save byte stays bit-exact, while `KLIB_DirectX_PlugIn.dll`'s boot `IDirect3D2::EnumDevices` callback takes a `+10`-instruction branch.

Adds a disc-gated real-disc cursor-to-pointer alignment and live loopback `/api/stream` WebSocket v2 proof (`titles/lego-chess/tests/cursor_alignment.rs`, #330): verifies `(320, 240)` hidden init sync and `/api/meta` `SoftwareAbsolute { requires_poll_release: true }` declaration, proves rendered TGA cursor alignment within `<= 2 px` (`0 px` observed) against `ControlStatus::pointer_pos`, frame-locked WS v2 pointer metadata (both PNG keyframes and XOR+RLE deltas), and `--cursor` crosshairs across New Player, Throne Room, Quick Game, 3D chessboard squares, and 2D overhead board squares, exercises `/watch` Human Take Over `POST /api/act` `click_poll` across UI buttons, the Throne Room Chess Table, 3D pawn movement (`1. e2-e4`), and 3D↔2D view toggling, and pins documented `#235` (`wontfix`) `Tab` `SetCursorPos` behavior + immediate `WM_MOUSEMOVE` re-sync with zero drift on released routes.

Re-pins LEGO Chess route expectations for core #338's DirectDraw surface reclamation (`titles/lego-chess/tests/lego_chess.rs`): every presented frame hash, audio mix hash, flip count, declared duration, and `prof1.lcp` byte stays bit-exact, while lower guest-heap addresses shift `intro`'s memory digest, MIDI-enabled route cursors by `+2`/`-6`/`-14` instructions (bankless `throne-room` unchanged), and one uninitialized top byte at `+0x0031` of `1save.lcs` (`0x22` → `0x21`, all other 190,919 bytes identical).

Fixes Throne Room Chess Table `(385, 285)` click semantics in `AGENTS.md` and `GUIDE` (#351): requires `click_poll` (`--poll --hold-ms 150`) rather than standard `click` (which hangs in the poll-release loop and spins `+155s` `declared_ms`). Strictly outside guest state; no route moved.

Adds the title-level agent playbook (`titles/lego-chess/AGENTS.md`) and enriches static `GUIDE: TitleGuide` metadata (#335): separates `click_poll` (UI buttons, green ticks, HUD icons, menus) from standard flip-held `click --hold-flips 3..6` (3D chessboard squares and Throne Room objects), documents live-verified 3D camera Rotate/Tilt controls (`(320,60)` expanded HUD arrows and `LeftShift+Arrow`), 2D/3D view toggling (`(440,60)` -> `(585,200)` with 2D HUD relocation and uniform `44×40` px grid), `F1` in-game Settings, Throne Room / Quick Game / Match HUD coordinates, 3D perspective rank heights, hazards, and five concrete agent goals. Strictly outside guest state; no route moved.

Declares static `GUIDE: TitleGuide` metadata (`SoftwareAbsolute { requires_poll_release: true }`, 60 Hz, `PauseToThink`, `click_poll` / `Space` poll-release / 50 ms `WM_CHAR` typing debounce / mid-match close hazard, Quick Game & Pirates vs AI checkmate goals, and `profiles\prof1.lcp`/`profiles\1save.lcs` save paths) and threads it through `run::main_with_guide` for `/api/meta`, `/api/controls`, and `/api/goals` (#311, core 1.2.0). Strictly outside guest state; no route moved.

On the roster (#143): `Lego Chess.exe`, V2.06, out of the Masterpiece pressing's `MAIN.Z`, an
InstallShield 3 archive the declared tree expands whole into `C:\Program Files\LEGO Media\Games\LEGO
Chess`, with the game's own strings, `Text.txt`, copied out of `_SETUP.LIB` beside it. A Minimum
install: the three `.RES` archives stay on the disc and are read where they lie. The declared
machine is the roster's baseline: Windows 98 SE, 640x480 at sixteen bits, a flip on a sixty-hertz
refresh, and the baseline processor until #147 measured the game's clock waits. Its CD answers
long names from its Joliet tree (#144), since its bumper, `D:\intro\Chess Bumper01.bmp`, is named
only there. It has no `glide2x.dll`, for the machine has no 3dfx card, and no
`KLIB_OpenGL_PlugIn.dll`, which no pressing shipped: each is told it is not there, as Windows 9x
tells it (#146).

Started, its C runtime runs, its framework registers its class and makes its window, and the run
stopped at its first wall, `USER32.dll!GetClipCursor`, called from 0x0045AC3C at cursor 15,940 with
nothing presented, until #147 answered it; where it stops now is in the newest paragraphs below.
Untagged until its release (#162).

The declared machine has a floppy drive, A:, with no disk in it (#145), as a 1998 PC had. The game's
CD check (0x405420) tests bit 0 of `GetLogicalDrives` once and never shifts, so with no A: it looked
at no drive and would ask for its disc for ever; with one it asks every letter its type, A: only
that, and finds `CDFS` and `LEGOCHESS` on D:. The game's main calls `GetSystemDefaultLangID`
before the check at 0x4087AF, so the first run past that call (#147) is the first to reach it. Until then core's shim tests stood
in: they make the check's calls as its code at 0x405420 makes them and find `D:\`. The rip's label
is tested to be `LEGOCHESS`, the label the check compares.

A member of `MAIN.Z` that will not expand, or expands to another size than its table gives, stops
the run at a wall naming it (#169, core 1.2.0), where the title was told the file was missing, and a
damaged KLIB plugin stopped at #146's wall, which said it was not the title's own. All 881 members
of a good rip expand, so the run is unchanged.

Its framework asks where the pointer is confined as it starts (#147), and is told the whole screen,
as Windows tells a program whose pointer is confined nowhere; it keeps the rectangle to hand back to
`ClipCursor` as it leaves. What `ClipCursor` is given is now kept and read back, as Windows does.
It goes on to its DirectInput devices and its sound, and the run stopped at #149's first wall, the
3D listener's `SetAllParameters`, called from 0x0044FE17 at cursor 214,521, still with nothing
presented. Its boot test now runs to the wall it stops at, on a budget of a million instructions
where it was a hundred thousand.

Its input and sound come up (#149). Its keyboard and mouse are set to the foreground, not
exclusively, and acquired, as the machine already answered. Its listener is set all at once, and
the CD audio device it opens by number opens with its data disc in the drive, as Windows' does, and
counts in tracks; it will be stopped and closed as the game leaves. Its music's stream will be
refused for want of a MIDI port, which it takes as no music, until #154. Its plugin walk then loads
the DirectX plugin, which asks DirectDraw for Direct3D 2 and, refused, calls through the pointer it
was not given: an access violation at 0x400014E1 that nothing took, so the run stopped at
`KERNEL32.dll!UnhandledExceptionFilter` at cursor 230,008.

DirectDraw now hands its DirectX plugin Direct3D 2 (#148), and the plugin lists the machine's device
from it. The walk goes on through all four plugins: the Glide plugin finds no `glide2x.dll`, the
Software plugin lists its own driver, and the OpenGL plugin is not there. The game's main starts,
takes its single-instance mutex, and stopped at `KERNEL32.dll!GetSystemDefaultLangID`, called from
0x004086E6 at cursor 260,309.

Its main goes on (#147): it is told the system's language is US English, finds its disc on D: with
no word to the player, which is #145's check passing at 0x004087AF, is told no screen saver is
enabled, so turns none off, and reads its three `.RES` archives from `D:\`. Its video setup's own
auto-select picks the DirectX plugin's Direct3D 2 device, as on a 1998 PC with a 3D card, takes the
screen at 640x480x16 and makes the device, and the run stopped at
`IDirect3DDevice2::EnumTextureFormats` at cursor 374,735.

The declared processor is a Pentium 166 (#147), family 5, where it was the roster's Pentium II 450:
the minimum the original pressing's 1998 UK manual gives, IB2G-CHE3, page 5, "CPU Pentium 166 MHz"
(archive.org item `LEGOChess-manual-EU-IB2G-CHE3`), and its later boxes repeat. The Masterpiece's own
manual and the 2002 US edition have no requirements page. The game waits by spinning on the clock,
half a second and then a second at boot and between its movies' frames, so the processor decides
what a second of waiting costs. Measured on a probe that skipped the movies: the two boot waits are
675 million instructions at 450 MHz, nine tenths of the boot, and 249 million at 166, and the boot
to its MIDI open took 4 seconds of the Mac mini's wall time where it took 8. No committed run reaches
the waits yet; their pin comes with #151, the first run to reach them.

Its DirectX plugin now lists the device's texture formats and makes it a viewport (#148), and its
framework takes the screen (#147): it confines the pointer to it, says a screen saver is running, as
programs of the time did to keep Alt+Tab away (Microsoft's Q161133, cited in core), and tells its own
window its size with `SendMessageA(WM_SIZE)`, where the run stopped, at cursor 376,609. Core's
`IDirectDraw2` is the object's `IDirectDraw4` face, whose `EnumDisplayModes` hands out DirectX 6's
124-byte `DDSURFACEDESC2` where DirectX 5 hands a 108-byte `DDSURFACEDESC`; the plugin lists modes
only through DirectDraw's first face, so nothing reaches that yet.

Its window is told its size, and is painted once its framework invalidates every window after
setting the mode (#147). The game's first movie clears the screen twice, its first two flips, and
its message pump takes what waits: the window is the active application's, is active and has the
keyboard (#196), which the pump waited for, and is painted; its window procedure acquires its
keyboard and mouse again as it is told it is in front. The game opens `intro\lmi.avi`, and the run
stopped at #151's first wall, `AVIFIL32.dll!AVIFileOpenA`, at cursor 767,882 after two flips.

Its first movie, the logo, opens through AVIFile (#151, core 1.2.0). The game reads its two streams'
headers, a video of 280 frames at 320x240 and 15 a second and its sound, PCM at 22,050 Hz in 8-bit
mono, reads the sound's format and makes its DirectSound buffer for it, and the run stopped at #151's
next wall, `AVIFIL32.dll!AVIStreamGetFrameOpen`, called from 0x0044B325 at cursor 768,839 after two
flips.

It takes the logo's frames as it asks for them (#151, core 1.2.0), each a 16-bit DIB of 320x240,
and hands the first to its DirectX plugin, which takes its back buffer's DC to draw it on. The run
stopped at #151's next wall, `MSVFW32.dll!DrawDibOpen`, called from 0x4000408D at cursor 768,882
after two flips.

Its DirectX plugin draws the logo's first frame doubled onto its back buffer, 640x480 from the
frame's 320x240, through DrawDib on the buffer's own DC, and lets the DC go (#151, core 1.2.0). The
run stopped at #150's wall, `AVIFIL32.dll!AVIStreamStart`, called from 0x0044B3A1 at cursor 768,941,
as the game starts the logo's sound, still after two flips.

First light (#150, core 1.2.0). The logo's sound starts with its first frame: the game reads its
start and length, puts eleven chunks of it, 1,470 samples each, into its DirectSound buffer and
plays the buffer looping, then flips. The logo plays a frame a flip, and the first frame that is not
one colour is flip 7, at cursor 45,093,881: the logo's frame 5, the first sliver of a brick at the
top of the screen, 52 greys no brighter than #212121 in x 102 to 117 and y 0 to 5, black to the eye.
It is the bytes predicted from FFmpeg's planes of the same picture, and the old tree's default-boot
first light byte for byte. Before it come the movie player's two clears, two flips the DirectX
plugin fills black whatever was drawn, and the logo's own black frames 2 to 4. The brick a person
first notices comes at flip 10. The old tree's first light, a chessboard splash, came from refusing
the movie; here the movies play, and the splash is the bumper after the intro.
`routes/first-light.route` is committed with its determinism gate, two replays side by side to flip
10 and a frame more, 84 million instructions. The boot test now ends by its budget inside the logo's
first frame. A run with no route went on: the logo played its 280 frames to the end, and the run
stopped at #151's next wall, `AVIFIL32.dll!AVIStreamGetFrameClose`, called from 0x0044B605 at cursor
2,582,262,607 after 282 flips.

Its intro plays (#151, core 1.2.0). As each movie ends its streams and frame getter are let go of,
its file staying open as the game never releases one, and the next opens: the logo, flips 0 to 283,
its 280 frames between the player's two clears either side; Krisalis' logo, flips 284 to 325, its 38
frames with no sound, held two seconds after; and the intro, 320x200 doubled to 640x400 at y 40, its
499 frames with their sound, flips 328 to 826. `routes/intro.route` plays the first two through and
the intro's first dozen frames, 3.7 billion instructions, with its determinism gate. It ends there
for two reasons, which its comment gives: every gate replays a committed route twice, and the lead
holds this title's routes to about four billion instructions a run for that, where the intro played
whole is 8.6 billion; and it cannot skip the intro, since the game's skip is Space, and after a
movie it waits for Space to come up in a loop that presents no frame (0x0040D220), while a key comes
up only at a flip, a route's or a person's. So a person who presses Space to skip a movie at a
window hangs the game there for now; #215 is to deliver what a person does between flips, and then a
route can skip with Space. A run with no route goes on: the intro plays to its end and the run stops
in the bumper, at `IDirect3D2::CreateMaterial`, called from 0x400027A9 at cursor 8,613,581,999 after
829 flips, #210's. Headless and untraced on the Mac mini, the logo played in real time, with 0.7% to
spare: its frames take 9.2 million instructions each, 15.1 frames a second at 139 million a second,
against its 15. The intro did not: its frames take 10.1 million each, 13.7 frames a second at 138
million a second, 0.91 of real time. The MacBook is not measured.

Space skips its movies (#215, core 1.2.0). The game ends a movie it lets be skipped, Krisalis' logo,
the intro and the story movies, when Space is down at its check after a frame's flip (0x0044B47C),
and then waits for Space and the left button to come up (0x0040D220), presenting nothing, where it
waited for ever, since a key came up only at a flip. The wait reads its pump, its keyboard and its
mouse each turn, and core now delivers what a person does at a title's own polls between flips, so
Space let go there is seen. `routes/skip-krisalis.route` plays the logo through, presses Space at
Krisalis' logo's fifth frame, flip 290, and lets it go at the 300th poll after it, in the wait's
98th turn: Krisalis' two-second hold is over at once, the game goes on, and the intro opens after
flip 294, where with Krisalis' logo played through it opened after flip 327. Its frame 10, flip
305, is byte for byte the frame `intro.route` presents at flip 338. The route ends there, at 2,975
million instructions, with its determinism gate. At a window, Space should skip a movie without
hanging the game once it is let go and the frame has stood core's `ASK_BETWEEN_FLIPS_MILLIS`, which
a person has yet to try on the MacBook. By their code, its 16 waits for an arrow key to come up (0x457200) read
the keyboard the same way, so a key let go between flips reaches them too.

Its movies' clock spins are passed (#217, core 1.2.0). Between frames the movie player reads
`QueryPerformanceCounter` from 0x0044B57D, 38 instructions a pass and about 4,400 passes a declared
millisecond: 99.996 % of a frame's instructions. The machine retires the passes that would read the
same millisecond at once.
- Headless on the MacBook, from its kit, the intro had played at 0.72 to 0.80 of real time, and at
  its window at 0.55 to 0.76, its music stretched.
- On the Mac mini the logo and the intro now play at about 40 times real time. The whole intro, 58
  declared seconds, runs in 7.1 s, against 67.6.
- It lands on the same machine. `intro.route` ends on main's digest, with every flip at its cursor,
  the same mix and each block of it handed over at the same flip, as its new test pins them. A run
  with no route still stops in the bumper at cursor 8,613,581,999 after 829 flips.
  `skip-krisalis.route` played to its wall stops in the bumper too, at cursor 7,908,916,035 after
  796 flips, on main's digest, in 4.0 s.
- The boot's two waits and Krisalis' hold poll for input as they wait, so they are not passed, and
  run at about 0.65 of real time on the Mac mini. No sound plays through them. At a window core now
  takes the pace as real time at the movie's first hold that has to wait, where it stretched up to
  half a second of the movie's sound by the holds' pace.

Its bumper presents (#210, core 1.2.0). Past the intro the game loads `intro\Chess Bumper01.bmp`
and `02.bmp` off the disc into two 256x256 textures, which its DirectX plugin makes in system memory
over the game's own pixels and loads into copies in video memory, and draws both, the LEGO logo and
the word chess on its chequerboard, on white, through Direct3D 2: flips 829 and 830 on
a run with no route. The run then stops at `KERNEL32.dll!UnhandledExceptionFilter`, called from
0x0047562D at cursor 8,645,403,111 after 831 flips: the game reads through a null pointer at
0x0045672F, having found none of the room's files. It looks for them by relative names in
directories it sets by relative names too, which the machine does not yet resolve against its
current directory, and at boot it sets an empty one (`SetCurrentDirectoryA` from 0x0045691B at
cursor 260,327), which Windows refuses and the machine takes (#171).

Its strings load, and its room's files are found (#171, core 1.2.0). At boot its main restores its
saved directory before it has saved it, `SetCurrentDirectoryA` of an empty name from 0x0045691B at
cursor 260,327, which now fails as Windows NT fails it, Windows 98's answer being unmeasured: the
directory stays where the game was installed, and `text.txt` is found beside it, where every run
before looked for it at the root and missed. Every run moves by 23,170 instructions from there, its
flips unchanged: first light is flip 7 at cursor 45,117,051, the brick flip 10 at 72,784,709, the
intro route's flip 340 at 3,695,193,660, and `skip-krisalis.route`'s flip 291 at 2,706,399,675 and
its flip 305 at 2,971,352,071; the test of the intro's clock spins (#217) pins the intro route's new
digest and flip lines, its mix unchanged. Past the bumper the game sets its own folders by name,
`profiles`, `sounds` and `menus\room`, each now its install directory's child, which its install
holds, and loads what is in them. The run stops at #153's wall, `MSACM32.dll!acmStreamOpen`, called
from 0x0044FA83 at cursor 8,616,780,716 after 831 flips, as the game decodes `sounds\chimp.wav`, an
MS ADPCM sound.

Its sounds decode (#153, core 1.2.0): its sample loader (0x0044F950) opens an ACM stream from each
MS ADPCM sound to PCM, sizes it, and decodes it, sixteen bits a sample, which
`MSACM32.dll!acmStreamOpen` stopped at; a sound of more than half a megabyte it decodes to eight,
which is a wall. On the way to its room it decodes fifteen, twelve at 11,025 Hz and three at 22,050,
all in one channel, to sixteen bits, each to its end. The run no longer stops: past the bumper, on a
run with no route, it presents the New Player form's buttons and boxes on black at flip 832, at
cursor 8,729,002,651, and from flip 833 its room with the form on the desk, a third of whose letters
do not yet draw (#210), and waits there for a player, flipping.

Every letter of its New Player form draws (#210, core 1.2.0): its glyphs are quads at one depth,
each overlapping the one before, and a triangle at one depth now has that depth exactly, where an
ulp of noise hid a third of them behind the ones they overlap. From flip 833 on a run with no route,
the first that shows the form whole, its words are the old tree's New Player form's to the eye; its
name and age boxes are not, the old tree having drawn them darker.

Its throne room presents, and the King is heard (#210, core 1.2.0). `routes/throne-room.route` plays
the logo through, skips Krisalis' logo and the intro with Space, each let go at the 300th poll after
the flip it went down at (#215), makes a new player at the New Player form with no name typed, which
the game names LEGO® Chess 1, takes it into the throne room, and closes the window. The bumper
presents at flips 303 and 304, while the game loads its rooms' files and decodes their first fifteen
sounds; with no profile saved it asks for a new player, flip 306 the form's buttons and boxes on
black and flip 307, at cursor 3,040,494,470, the form on parchment between the inkpot and the quill,
its name box's caret first on at flip 319. The route moves the pointer to the tick and presses it at
flip 330, letting go at the 300th poll, since the game waits for the button to come up presenting
nothing; the game saves the player, `profiles\prof1.lcp` and `profiles\1save.lcs`, and lists it
under "Who's playing?", and the tick, pressed again at flip 370, takes the only player in. The game
decodes twelve more sounds, draws the throne room with `D3DTBLEND_MODULATEALPHA` too, where the run
walled before, and presents it from flip 372, at 3,115,117,442, the camera flying in to the King by
flip 380, as he starts speaking at flip 374: one of those sounds, decoded through ACM (#153). It is
the only one in the mix since the bumper while the machine has no MIDI port for the room's tune,
which the game asks for on the tick and is refused (#154). The window is closed at flip 400, and the
game leaves, exiting 0 at 3,167,796,048 after 401 flips: the line a headless run of the route from
the kit ends on, given a fresh `--data-root`, as the route says, since beside the rip its save would
land among the live ones. Its test pins five of its pictures, the blend of the form's name box, the
King's line in the mix and where it starts, and has its determinism gate. No 3D buffer plays on the
way; the first a run meets is likely in a game of chess (#158), whose pieces' sounds move.

Compared by eye with the old tree's New Player form (the frame its earlier, private tree reached and
kept, `fixtures/menus/lego-chess.png` there, which no committed doc of this repo holds), the form is
the same parchment, room, words and buttons, and these differ. The name and age boxes: the plugin
draws them in the old tree's own grey, 0x424142, at a vertex alpha of 0x40 with alpha blending on,
so they are a quarter grey over the parchment, 0x101010 over black, where the old tree drew that
grey opaque. The letters: thinner and softer here, and the age box 30 pixels wide where it was 34,
its 1 two pixels further right, since the game makes its font a 4444 texture from the formats this
machine's device lists, where the old tree's device offered 1555 and the font was one bit of alpha
there. The caret: the old frame has it on, opaque white; here it is off at flip 307 and on, half
white, from flip 319, the two taken at different points of its blink. Elsewhere 73,503 of 307,200
pixels differ at all, but only 10,954 by more than 24 in a channel: a pixel wide along edges and in
the quill's and the inkpot label's fine textures, and by one 565 step over flat parchment and desk,
most likely because the two sample textures from different texel centres. Of the test's five pinned
pictures, these two, the form at flip 307 and with its caret at 319, are the ones compared by eye
with a picture. The bumper, 303, was compared only with the hash the old tree kept of its 565
screen, `0cb0900f…`, where this one's is `25f14ef6…`; "Who's playing?", 340, and the throne room,
380, with nothing, the old tree never having got there. The route then closes the window at flip 400
and the game exits 0; left alone it would wait in the throne room for the player to choose what to
play, which #157 and #158 take.

Its pump hears the characters its keys type (#157, core 1.2.0): `TranslateMessage` now posts a key's
`WM_CHAR`, the US keyboard's character with the modifiers the game has read, and its window
procedure keeps it for its text boxes (0x0045C746), which take it once a frame (0x00448320). Its
routes that press Space hear a space after it, one more message for its pump, so a Space let go at
a poll after its flip is let go two polls sooner in the game's own work. `skip-krisalis.route`'s
flip 291 is at 2,706,399,631 and its flip 305 at 2,971,352,027, 44 instructions sooner, and
`throne-room.route` exits 0 at 3,167,796,074 after 401 flips, 26 later, its flip 372 at
3,115,117,468, the throne room's first. Their pictures, mixes and saves are unchanged.
`first-light.route` and `intro.route` press no key and do not move.

A name is typed at its New Player form, and its throne room's chess board opens the Quick Game
screen (#157). `routes/throne-room.route` now types Ada into the name box a key at a time, Shift for
her capital, where it typed nothing and the game named its player LEGO® Chess 1. The box reads the
character the newest key typed once a frame, from its `WM_CHAR` (0x00448320), and takes it when it
is not what it read the frame before and at least 50 ms have passed since the last it took; a key
let go clears it, so the route lets each key go before the next goes down: A from flip 322, Ad from
329 and Ada from 335. The tick saves her, `profiles\prof1.lcp` beginning with her
name, lists her under "Who's playing?" from flip 352, and takes her into the throne room from flip
392, where the King starts speaking at 394. The room's camera turns after the pointer, so what is
under a pointer held still changes as it turns; at (385,285) the board stays under it, named
"Quick game". The route points there at flip 405 and clicks at 430, and the Quick Game screen
presents whole from flip 432, white played by a person and black by the computer, where #158
starts a game. The window is closed at flip 470, and the game exits 0 at 3,246,017,664 after 471
flips. The King's line has died away by the Quick Game screen's third flip, and nothing more is
heard. The test reads the name out of the saved profile and pins the named form, "Who's playing?",
the King, the board named "Quick game" under the pointer the flip before the click, and the Quick
Game screen, the mix from the throne room on, and its determinism gate.

Its pointer, which it draws itself with the Windows one hidden, follows the mouse one for one, as
before. Its one `SetCursorPos` (0x00457810, from 0x004113C0) is not its camera presets but Tab in a
game (0x0040F5F0): it steps the pointer through six points on the screen, the game's buttons, as its
manual's "TAB cycles through the buttons on the game screen" says. The game reads its pointer only
from `WM_MOUSEMOVE`, and core posts none at a `SetCursorPos`, where Wine's server queues one at
every call; so after Tab its pointer stays where it was until the mouse moves. That is tracked as
#235 under #142, since Hot Wheels, Alpha Team and Rock Raiders call `SetCursorPos` too, Hot Wheels
every frame.

Its music is heard (#156, core 1.2.0). The roster names Roland's `GM16.DLS` as its bank, read where
it lies loose on the player's own LEGO Racers or Rock Raiders disc, and with it the machine has
the GS Wavetable synth: the game's MIDI init opens its stream on the mapper while the bumper stands, at
flip 304, and the throne room's tune, `staunton\tune.mid`, plays on it from the room's first flip, 392,
the game's callback refilling a buffer of 48 ticks, a quarter of a second, each time one is done, from
inside the callback on WINMM's player thread (#154). The game sets the music to 0xFA00 for a new
player, 2.25 dB down. `throne-room.route` now ends at 3,246,057,181 after 471 flips, its flips later by
the 31,217 instructions to flip 392 (39,517 to exit) the player and the callback retire, every picture
the test pins the same; its test pins the one open, the tune from the room's first flip under the
King's line and on through the Quick Game screen, the mix from there, and its determinism gate holds
with the bank. A run of the title under a key the roster does not list, so with no bank to find, a
test of its own, is the bankless run to its end (3,246,017,664 after 471 flips): both opens refused,
silent from the bumper until the King and silent again on the Quick Game screen, his line keeping its
hash.

Its four tunes, measured through the synth with that bank at the game's 0xFA00 (each Standard MIDI
File played straight into the synth, 32 voices): `tune.mid`, the throne room's, 2,975 notes over 240.0
s, -25.5 dBFS RMS and -9.5 at its peak; `stune.mid`, a Staunton game's, 3,162 notes over 240.0 s,
-24.2 and -8.3; `ptune.MID`, Pirates', 3,535 over 240.0 s, -23.5 and -6.2; `wtune.mid`, Western's, 4,961
over 236.0 s, -25.9 and -8.8; none past full scale. The Western tune's Shaker, the GS kit's key 82,
sounds: its 536 hits alone peak at -27.2 dBFS.

A game of chess plays to checkmate, and a game against the computer starts (#158, core 1.2.0).
Oxford Softworks' chess engine allocates its working table with `GlobalAlloc(0x20, size + 4)`
(`GMEM_NODISCARD`, fixed memory) and `GlobalLock` at 0x0046E9FE as a match starts, and frees it with
`GlobalUnlock` (0x0046EA2E) and `GlobalFree` (0x0046EA38) on leaving the match; core now answers
`GlobalLock` and `GlobalUnlock` for fixed blocks, and no further wall appears across a full game.
`routes/checkmate.route` extends `throne-room.route` from the Quick Game screen: it toggles Black
from computer to human (keeping matched Western sets with capture animations on), clicks the green
tick, opens both 16-bit Video 1 Advisors (`sherriff.avi`, `baddude.avi`, #152) and `wtune.mid`
(#156), and plays Scholar's Mate (`1. e4 e5 2. Bc4 Nc6 3. Qh5 Nf6 4. Qxf7#`), rotating the board
180 degrees after each move. `4. Qxf7#` launches the pawn-shaped iris wipe into the Western
Queen-captures-Pawn 3D capture cartoon (12 stereo MS ADPCM sound effects) and presents `"Checkmate!
Congratulations, you win!"` with its checkmate fanfare. Clicking the dialog's green tick frees the
engine table, returns to the throne room (`tune.mid` and its 12 sounds), and closing the window at
flip 4310 exits 0 at cursor 11,685,933,862 after 4,311 flips (109,017 declared ms). Its test pins
five frames (board ready at 555, capture wipe at 2180, capture cartoon at 3500, checkmate dialog at
4250, throne room return at 4295), all 54 ACM streams, all three MIDI opens, the mix from the match
onward, and its side-by-side determinism gate (machine, frames, audio mix and saves). Sending
`Close` mid-game does not exit on `WM_QUIT` (it hits core's 5,000 ms close grace); leaving through
the checkmate dialog returns to the throne room where `Close` exits 0.

No 3D DirectSound secondary buffer is ever created in LEGO Chess (the check carried from #153).
`0x0044FF80` is the sole function referencing `IID_IDirectSound3DBuffer` (0x47D628 at 0x0045009A),
gated on KLIB sample flag `0x8000` (`DSBCAPS_CTRL3D | DSBCAPS_MUTE3DATMAXDISTANCE`); its only caller
is `0x004506A0` (at 0x00450705), whose 17 direct callers (and 0 indirect references) in
`Lego Chess.exe` all pass flag `0x1` (`DSBCAPS_CTRLVOLUME`), never `0x8000`. The game initializes
`IDirectSound3DListener` at boot as part of KLIB's shared sound init, and plays all 54 decoded
samples across a match (15 UI/room, 12 throne room, 2 Western board, 12 capture cartoon stereo SFX,
1 checkmate fanfare, 12 throne room re-entry) as 2D `IDirectSoundBuffer` voices mixed alongside the
GS Wavetable synth.

Against the computer, a Quick Game plays three replies (`1. e3`, `2. Nf3`, `3. d3`, all staying on
ranks 1-3 so moves 1 and 2 cannot trigger a capture cartoon, answered by Black on ranks 5-8) with
no wall, covered by its own test rather than a committed route. At engine init
(0x0046B3A3 -> 0x0046EEFF) the engine seeds the CRT LCG (`srand(time(NULL))`, 1-second resolution on
the declared clock), and each computer turn (0x00466F52) draws from that same CRT `rand()` — shared
with 3D piece and Advisor animations — playing a random legal move before iterative deepening
(0x00464F6E) when `rand() % 100 + 1 <= 100 - difficulty` (75% at default difficulty 25, 0% at
difficulty 100); during search, `0x0040D4B0` yields every 9th call once 15 declared ms have elapsed
to pump messages and draw. Because any core change that shifts instruction count can cross a
declared-second boundary at `srand(time())`, alter how many animation `rand()` calls run before or
during search yields, or shift timed search bounds (0x00464C7A), a core change can alter the
computer's replies and break a recorded vs-computer route; the test therefore checks that Black's
half of the board changes after each of White's three moves without pinning fragile engine-move
hashes. Measured at the declared Pentium 166 MHz processor: default difficulty 25 replies in under
1 flip (< 17 declared ms) both in opening book (`RCBOOK.BOK`: `1. e4 e5 2. Nf3 Nc6 3. Nc3 Bb4`) and
out of book on random-move hits (`1. h3 e6 2. a3 f5 3. g3 Nf6`); difficulty 100 (0% random, full
alpha-beta search) out of book (`1. h3 Nc6 2. a3 e5 3. g3 Bc5`) thinks for 4,166 ms (126 flips,
~692M insns), 1,144 ms (36 flips, ~190M insns), and 4,666 ms (142 flips, ~775M insns) declared.

Players and saved games persist and reload across runs over a shared `--data-root` with no new core
walls (#159). `Lego Chess.exe` does not import `FindFirstFileA`; startup profile discovery
(`0x0041DE60`) changes directory to `profiles` and opens `prof1.lcp`, `prof2.lcp`, ... sequentially
via `CreateFileA` until missing, and all saves land in `<data-root>/profile/` through the existing
`Tree::profile` overlay. Two committed routes prove the round-trip:
- `routes/save-game.route` (Run 1, fresh `--data-root`): registers `Ada`, starts a two-player
  Western Quick Game, plays `1. e4 e5`, opens Options -> Save Game, clears `....` and names slot 1
  `'Game'`, confirms the save (writing `profiles\1save.lcs`), resigns cleanly via `Escape` -> green
  tick, and exits 0 at cursor 6,114,083,756 after 1,081 flips (47,500 declared ms).
- `routes/load-game.route` (Run 2, over the same `--data-root`): skips the New Player form straight
  to `"Who's playing?"` with `Ada` highlighted, enters the throne room, starts a default Quick Game
  (Black = computer), opens Options -> Load Game, loads slot 1 `'Game'` (replaying `1. e4 e5` and
  restoring two-player mode), plays `2. Bf1-c4` on the restored board, resigns cleanly (showing both
  sides restored to human on the Quick Game screen), and exits 0 at cursor 5,168,222,319 after 826
  flips (37,717 declared ms).

Observed saved file formats (proven from `Lego Chess.exe` disassembly and the test run's bytes):
- `profiles\prof%d.lcp` (4,544 bytes / `0x11C0`, buffer `0x00653C60`, sha256 `dfd46ce8…`): first
  name (`0x0000`, 20 B NUL-terminated, `"Ada\0"`), last name (`0x0014`, 20 B), age (`0x0028`, 1 B,
  hardcoded `0x18` = 24 at `0x00416A92`), zeroed on a fresh profile (`0x002C..0x112B`,
  story/scrapbook progress tables from disassembly), 27 dwords initialized to `-1`
  (`0x112C..0x1197`, tutorial/puzzle completion markers), SFX and music volumes (`0x11AC..0x11AD`,
  default `200`, `200`), 15 in-game settings toggle bytes (`0x11AE..0x11BC`), and default
  timed-game clock minutes (`0x11BD..0x11BE`, `60`, `60`).
- `profiles\%dsave.lcs` (190,920 bytes / `0x2E9C8`, buffer `0x004C82E0`, sha256 `10f16ddf…`): 10
  fixed-size slots of 19,092 bytes (`0x4A94`) each (slots 0..7 exposed in the Save/Load UI,
  initialized to `"....\0"` with empty marker `-1` at `+0x4030`; slots 8..9 zeroed). Each slot
  (`0x00669800`) packs: slot label (`+0x0000`, 40 B NUL-terminated, `"Game\0"`), engine
  computer-control bitmask (`+0x0028`, u16, `0` = two-player), up to 2,048 8-byte move structs
  (`+0x002A..+0x4029`: ply 0 `0x34 -> 0x24` = `e2-e4`, ply 1 `0x0C -> 0x1C` = `e7-e5`), ply count
  (`+0x402C`, u32 = `2`), active marker (`+0x4030`, i32 = `0`), board theme / White & Black piece
  sets / sub-variant / engine randomness (`+0x4035..+0x4039` = `0, 0, 0, 0, 75`), clocks and mode /
  cartoons / human-player flags (`+0x403C..+0x4050`: `whuman = 1`, `bhuman = 1`), the initial
  32 x 80-byte 3D piece table (`+0x4054..+0x4A53`), and the initial 64-byte piece-ID board map
  (`+0x4A54..+0x4A93`). On load (`0x004078E0`), the game restores the settings and starting board
  state and replays the recorded move list.
- `ChessSave.che`: confirmed unreferenced dead code in Masterpiece V2.06 `Lego Chess.exe`. The
  string (`0x004810BC`) is referenced only by `0x0040EA10` (save with `asctime(localtime(time()))`)
  and `0x0040EBF0` (load), which — along with their Oxford Softworks harness helpers `0x0040E580`,
  `0x0040E8B0`, `0x0040E900`, `0x0040E990` — have 0 direct calls and 0 function-pointer references
  in the binary.

Its tests pin the exact fields and sha256s of `PROF1.LCP` and `1SAVE.LCS`, all 9 key visual frames
across both runs, camera-shift-invariant pawn-color checks on `e7`, `e5`, and `e4` proving the
restored board differs from the initial position, and a side-by-side determinism gate verifying
identical machine state, frames, audio mixes, and saved files across two independent data roots.
