# Controls

[Back to README](../README.md)

A connected controller works, as does the keyboard while the window has focus.

### Default keyboard layout

| Keys | Controller |
|---|---|
| W/A/S/D, I/J/K/L | Left stick, right stick |
| Arrows | D-pad |
| Enter, Backspace, X, Y | A, B, X, Y |
| Q/E, Z/C | Shoulders, triggers |
| F/H | Stick clicks |
| Esc, Tab | Menu, View |

### PC-style layout (`VICTORY_KBM_PC=1`)

| Input | Controller |
|---|---|
| W/A/S/D | Left stick |
| I/J/K/L | Right stick fallback |
| Mouse | Right stick when locked |
| `F2`, backtick/tilde or `F6` | Toggles mouse lock |
| Left / right mouse | RT / LT |
| Left Shift / Right Shift, Enter | A |
| Space, X | X |
| R, Backspace | B |
| F | Y |
| Tab | LB |
| Q | RB |
| Left Ctrl / Right Ctrl | L3 |
| C, Caps Lock, H, middle mouse | R3 |
| E, Right arrow | D-pad Right |
| Up arrow, M | D-pad Up |
| Down arrow, Z | D-pad Down |
| Left arrow, G | D-pad Left |
| Esc | Menu (also unlocks the mouse) |
| P | Pause/Map (also unlocks the mouse) |
| V | View |

`VICTORY_MOUSE_SENS` scales mouse look; `VICTORY_MOUSE_INVERT_Y=1` inverts Y.

### DualSense (`VICTORY_DUALSENSE=1`)

- Light bar, adaptive triggers and actuator haptics, as sent by the PS5 build.
- Two PS5-only behaviours are ported: the R2 throttle notch in vehicles, and
  how a single rumble strength is split between the two motors.
- Rumble adds to the haptics.
- Light bar and trigger output goes through `/dev/hidrawN`, which **must be
  writable by you** (Steam's udev rules do this).
- Haptics use channels 3 and 4 of the controller's USB audio device.
- **Haptics need wired USB.** Light bar and triggers over Bluetooth are untested.

### DualShock 4 (`VICTORY_DUALSHOCK=1`)

Light bar colours only, over USB or Bluetooth. No adaptive triggers or actuator
haptics.

`VICTORY_RUMBLE_GAIN` and `VICTORY_DUALSENSE_RUMBLE=0` apply to both Sony
controllers.
