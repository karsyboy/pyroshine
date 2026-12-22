# Diagnose controller hotplug through Lutris

Use this Windows probe in place of a game to see how Wine/Proton presents a
controller connected after startup. It records Raw Input and DirectInput
identities, XInput slots, and Windows device arrival and removal notifications.

1. On the Pyroshine host with MinGW-w64 installed, build the probe from the
   repository root. The command creates `controller-hotplug.exe`.

   ```sh
   sh examples/controller-hotplug/build.sh "$PWD/private/controller-hotplug"
   ```

2. In Lutris, add a locally installed game. Name it **Pyroshine Controller
   Hotplug**, choose **Wine**, and select the new executable. Use a dedicated
   prefix such as `private/controller-hotplug/prefix` and select the same
   Wine/Proton runner used by the game. Use absolute paths in Lutris.
3. In Pyroshine's **Library**, open the new Lutris entry. Set the same
   **Controller type** and **Sony controller transport** as the game. If you
   are comparing USB and Bluetooth, keep the controller model and runner
   fixed. Start a fresh session after applying each change.
4. On Apple TV, start the probe from Moonlight with the controller disconnected.
   Once the window says **READY**, connect the controller, move a stick or
   press a button, then disconnect and reconnect it. Close the probe to end
   the run.
5. On the host, read `controller-hotplug.log` next to the executable. Copy the
   log before the next run. For a cold-start comparison, connect the controller
   before starting the probe and follow the same steps.

`raw=054c:05c4/0001:0005` is the virtual DUALSHOCK 4's Raw Input HID identity.
Compare the DirectInput VID/PID, the XInput slots and the timestamps of
`WM_INPUT_DEVICE_CHANGE` and `WM_DEVICECHANGE` before and after the addition.
The diagnostic polls each Windows API, so a device can appear in the log
without an arrival notification. It cannot establish which API a specific
game uses or what glyphs that game will display.

To test Wine's direct device watcher in Game Mode, set the DWORD
`DisableUdevd` to `1` under
`HKEY_LOCAL_MACHINE\System\CurrentControlSet\Services\WineBus` in the probe's
dedicated prefix. Close all Wine processes for that prefix before the next
run. With this setting Wine uses inotify to discover sandbox device nodes as
soon as Pyroshine publishes their names.

To inspect drift or axis mapping, set the probe's Lutris arguments to
`--read-raw`. Leave both sticks untouched for a few seconds, then move only the
right stick vertically and release it. Compare the `HID axes` lines before,
during and after the movement. These are the axis values Wine exposes in the
HID report, alongside its report ID and length. Run this mode separately from
identification tests because consuming HID input can affect Sony XInput
fallback in some Proton builds.
