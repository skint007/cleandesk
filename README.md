# CleanDesk

Remote desktop for computers on your own tailnet, with a directory that shows which ones are online.

| Program | Runs on | Does |
|---|---|---|
| `cleandesk-server` | one always-on machine | Keeps the directory and introduces viewers to computers |
| `cleandesk-agent` | each computer to control | Shares the screen and accepts input |
| `cleandesk-viewer` | wherever you sit | Shows the directory and the remote screen |

Screen and input traffic goes straight from viewer to agent. Everything relies on Tailscale for
encryption, so the server and agent listen only on the Tailscale address unless you pass `--bind`.

## Status

| | Control it | View from it |
|---|---|---|
| Linux, Wayland (tested on KDE Plasma 6) | yes | yes |
| Windows 11 | yes, including the login screen | not tested |
| macOS 27 | yes, while someone is signed in | not tested |

Not there yet: seeing several monitors at once, copying anything but text, the Linux login screen, and
sending shortcuts such as Alt+Tab from a viewer that does not run on Wayland.

## Set up

After an update, the server, viewers and agents may refuse each other until all of them have it. Computers can
[update themselves](#updates).

Build with `cargo build --release`. The programs end up in `target/release`. This needs Rust 1.96 or newer, CMake,
and on Linux the PipeWire, ALSA and Clang development packages. On x86 computers, `nasm` has to be installed too,
or video encoding would take twice as long. For Windows, run `packaging/windows/build.sh` on Linux with Docker; the
programs end up in `target/win/x86_64-pc-windows-gnu/release`.

On the server:

    cleandesk-server serve                    # or use packaging/cleandesk-server.service
    cleandesk-server add-viewer NAME --admin  # prints an access token for the viewer
    cleandesk-server enroll-code              # prints a code for one computer, valid for an hour

After that, an admin can do the rest in the viewer, see [Settings](#settings).

These two, and the commands under [Access](#access), must use the same database as the running server. With the packaged service, that means
running them as root with `--db /var/lib/cleandesk/server.db`.

On Arch Linux, install the package from the [paw](https://github.com/skint007/paw) repository. The first line
adds that repository and is only needed once:

    curl -fsSL https://raw.githubusercontent.com/skint007/paw/main/install.sh | bash
    sudo pacman -Syu cleandesk

If Tailscale is new there, connect it too:

    sudo systemctl enable --now tailscaled
    sudo tailscale up

That is all a computer needs to run the viewer. To let it be controlled as well, run this as the user who uses
the desktop:

    cleandesk-agent setup --server SERVER --code CODE    # add --unattended to skip approval

The desktop asks for permission to share the screen. On KDE, leave "Allow the application to do this without
asking next time" ticked, or it will ask every time. Updates come with `pacman -Syu`. The agent switches to the
new version right after that, or once nobody is connected any more. Its log says which version runs:
`journalctl --user -u app-dev.skint007.cleandesk`.

If CleanDesk was installed by hand before, remove `~/.local/bin/cleandesk-*`,
`~/.config/systemd/user/app-dev.skint007.cleandesk.service` and
`~/.local/share/applications/dev.skint007.cleandesk*` first, because these come before the package. Then run
`cleandesk-agent setup` without options. The computer keeps its place in the directory.

On any other Linux computer to control, copy the program and `packaging/cleandesk` to `~/.local/bin`, and the files
in `packaging` to where their comments say. The program needs PipeWire and the ALSA library (`libasound.so.2`), which
desktops usually have. The `.desktop` files go to `~/.local/share/applications`. Then use the same command,
or do it step by step:

    cleandesk-agent enroll --server SERVER --code CODE   # add --unattended to skip approval
    cleandesk-agent authorize                            # approve the desktop's own dialog once
    cleandesk-agent run                                  # or use packaging/app-dev.skint007.cleandesk.service

If nobody can answer the desktop's dialog on KDE, approve CleanDesk ahead of time instead. This works only when the
agent runs from the packaged service, because KDE identifies it by the service name:

    flatpak permission-set kde-authorized remote-desktop dev.skint007.cleandesk yes

On each Windows computer, as an administrator:

    .\cleandesk-agent.exe enroll --server SERVER --code CODE
    .\cleandesk-agent.exe install

This installs a service that runs as SYSTEM, which it needs to show the login screen. It accepts
connections only from Tailscale addresses. Its key and logs are in `C:\ProgramData\CleanDesk`. If
`cleandesk-viewer.exe` is in the same folder, it is installed too, and the icon's menu can open it. CleanDesk is then
in the Start menu.

On each Mac to control, from a copy of this repository and with Rust, CMake and the Xcode command line tools
installed:

    cargo run --release -p cleandesk-agent -- enroll --server SERVER --code CODE
    packaging/macos/install.sh

Then allow CleanDesk Agent in System Settings under Privacy & Security, in both of these sections:

- Screen & System Audio Recording
- System & App Protection Override, for the mouse and keyboard. Add the app with +, then choose Override
  System Protections. macOS 27.0 to 27.2 call this Device Control and Data Access, and older versions
  Accessibility.

macOS sometimes asks again whether the app may record the screen directly. Connecting wakes the
display. If the Mac is set to unlock with an Apple Watch, that can unlock it. Run `install.sh` again to update. It signs the app with a certificate it creates on that
Mac, so the permissions carry over. Anyone who can read `~/Library/Application Support/cleandesk` could
sign a program that inherits them.

Then start CleanDesk and enter the server and the access token, or an invite code and your name.

## Start and quit

Start CleanDesk from the application menu or the Start menu, or with the command `cleandesk`. That opens the viewer, or
brings back its window if one is already open. For another window, use `cleandesk-viewer`, or "New window" in the menu of
the icon on Linux. If the computer is set up to be controlled and its agent is not running, any of these also starts the
agent. On a Mac, where there is only the agent, use `cleandesk` or open CleanDesk Agent in Applications.

"Quit" in the menu of the tray icon closes the agent, so that nobody can connect to the computer. It asks first if someone
is connected. The agent comes back at the next login, when the computer is restarted, or when someone starts CleanDesk.
On Windows, this is for everyone who uses the computer, and it cannot be reached at the login screen either until then.

On Windows, a terminal only knows the command `cleandesk` after signing in again. Everyone who is signed in at the computer
may start the service, but only administrators may stop it.

## Updates

Agents and viewers can get new versions from your server by themselves. They look every ten minutes. An agent
installs a new version as soon as nobody is connected, and goes back to the one before if the new one does not stay
connected to the server. A viewer installs it right away. Its window then starts again by itself, but not during a
session or while you are typing or in the settings. What a package manager has installed stays with the package manager,
but both start again after its updates too. The server itself is not updated this way.

The programs only accept updates that you have signed. The key stays on your own computer, so someone who breaks
into the server cannot use it to take over the others. To set this up, once:

1. Create the key: `cargo run -p cleandesk-release -- new-key FILE`. Keep a copy somewhere safe. Whoever has it can
   take over your computers, and without it they accept no more updates.
2. Put the public key that this prints in `crates/update/publisher.pub`. The programs you build from then on accept
   your updates, and only yours.
3. Install these programs everywhere, one last time by hand.
4. On the server, set `CLEANDESK_UPDATES` to a folder, as the packaged service does.

To publish a version, change it in `Cargo.toml`, run `cargo check` to bring it into `Cargo.lock`, commit, and
install it on the server first. Then run `packaging/release.sh`. The file says what it needs.

The script also moves the branch `release`, which the package for Arch Linux is built from. So Arch computers get a
version with `pacman -Syu` within a day after it was published, and nothing before that.

If a version turns out to be bad although it stays connected, turn off "Offer updates to computers" in the viewer's
settings under Server, so that no more computers install it. Then publish a fixed one with a higher number and turn
it on again. If the viewer cannot connect any more, because it needs that update itself, turn it on with
`cleandesk-server offer-updates on`. Computers never go back to a
lower one by themselves.

## Access

- **Ask first** (the default): someone at the computer has to allow each connection within 30 seconds. They
  see your name if you have entered one in the viewer's settings, and which viewer you are connecting from. With
  "Always allow", the computer does not ask about that viewer again.
- **Unattended**: connections start right away. A notification with the names stays up while anybody is connected.

Admin viewers can switch between the two in a computer's menu, and rename or remove it there. A change to "Ask first"
also counts for someone who is just connecting. A computer that has just lost the server asks too, because it cannot
know whether that was changed. The person at the computer can choose as well, from the CleanDesk icon in the tray (in
the menu bar on a Mac). They have the last word: once they have chosen "Ask me first", only they can change it back.
The computer remembers that itself and asks no matter what the server says, except about those whom someone there
always allowed. If it cannot save such a choice, for example because the disk is full, the menu says so, and it keeps
trying.

"Always allow" can only be chosen in the question at that computer. To take it back, use "Stop always allowing" in
the icon's menu there. Admins and the computer's owner can also do it in the viewer, with "Ask again" where they
share the computer. That works while the computer is offline too: it then hears of it when it comes back. A session that is open goes on,
and someone who was just about to connect can still do so for up to 30 seconds. Someone who
was removed from the server and invited again has to ask again, also with the same name. The computer relies on the
server to say who is connecting, so whoever breaks into the server could pass for someone who is always allowed.

The icon turns orange while someone is connected, and its menu can end each session. If the viewer is installed
on the same computer, the menu also has "Open CleanDesk" (not on a Mac). It brings back the viewer's window if
one is already open.

Windows hides new icons behind the arrow next to the clock. Drag it from there to the taskbar to keep it
visible. On Linux the icon needs a desktop that shows StatusNotifierItem icons, such as KDE.

Viewers who are not admins see only their own computers and those that are shared with them, and can connect only to
those. An admin chooses who owns a computer, in its menu in the list. Owners can share theirs with others, unless
an admin turns that off.

Admins manage all of this in the viewer's settings, or on the server:

    cleandesk-server invite                   # prints an invite code, valid for an hour
    cleandesk-server add-viewer NAME          # prints an access token instead
    cleandesk-server make-admin NAME          # and "make-member" to take it back
    cleandesk-server share NAME COMPUTER      # and "unshare" to take it back
    cleandesk-server list-viewers             # shows who can connect to what

`cleandesk-server remove-viewer NAME` revokes access to the directory and to new connections. Neither that nor
`unshare` cuts off a session that is already open. If the viewer was just about to connect, it can still do so
for up to 30 seconds. To be sure, end the session from the CleanDesk icon at that computer afterwards.

## The list of computers

Just start typing to find a computer, and press Enter to connect to the first one that is online. The computer that
you are using is marked as "This PC".

## Settings

"Settings" in the viewer has the connection to the server, what happens in sessions, and which version you have. The
version of the agent is in the tooltip of its icon. Under "Sharing your PC" you choose who can connect to the computers
that you own.

Admins also find:

- **People**: invite someone with a short code, choose what they can connect to, make them an admin or remove them.
  There is always at least one admin.
- **Add computer**: a code for a new computer, with the command to run there.
- **Server**: its status, the version of each computer, and three settings: whether updates are offered, whether
  members can share their own computers, and how long new codes are valid.

Codes work once. After ten wrong ones, the server accepts no more from that address for ten minutes.

## Viewing and controlling

Every session starts with only viewing: you see the screen, but nothing you do reaches the other computer, so
you do not get in the way of someone who is using it. Click the arrow in the session's bar to take control,
and the eye to only watch again. While viewing, you also see the other computer's pointer.
While controlling a Windows computer, your own pointer takes the shape that it has there, such as the arrows for
resizing a window.

Between the two is pointing: the other person sees your pointer with your name on it and keeps their own mouse.
Your pointer and your drawings have a color that the other computer chooses, so that everybody there has another one.
A click makes a ripple there, to say "here", and with the other tools you can draw on their screen. Drawings
fade after 4 seconds unless you turn that off, and are gone when you leave this mode. Clicks go through them.
On Linux this needs a desktop with the layer shell protocol, such as KDE. It does not show on a lock screen.

The bar hides after a moment. Rest the pointer in the middle of the top edge to get it back, or keep it
open with the pin. The line that stays there is blue while viewing, purple while pointing and
orange while controlling. Hover over an icon to see what it does.

If the computer has more than one screen, the bar has a list to choose from.

The sliders in the bar say how good the picture should be. This is only about your own picture, and the viewer
remembers it:

- **Auto** follows the connection: sharp and smooth if it is fast, and less of both if it is not.
- **Best** is always as sharp as possible, which can lag on a slow connection.
- **Balanced** needs at most 5 Mbit/s, and **Low data** at most 1 Mbit/s.

While someone is connected, a red outline goes around the screen that they see, in every mode, so that whoever sits
there always notices. Clicks go through it. If the viewer is installed on that computer, its settings there have the
color and thickness, under "Connection and profile". Whoever is connected cannot change them. The outline is not in the
picture that the viewer gets on KDE, Windows and Macs. On other Linux desktops it is, and those without the layer shell
protocol show none. It does not show on the lock screen, except where Windows asks for the password.

While someone is connected, the computer and its screen do not go to sleep by themselves, also if they only watch or
copy files. Afterwards, the computer's own settings apply again. Someone there can still put it to sleep. On Linux,
the desktop has to have the Inhibit portal, as KDE does.

## Several people at once

Up to 4 people can be connected to a computer at the same time. All of them see the same screen, but only one has
control. Whoever wants it while somebody else has it asks them: they have 10 seconds to answer, and no answer means no.
An admin or the computer's owner gets it even without an answer. The bar shows who is there and who controls, each with
their own color.

With "Ask first", each person needs a yes of their own. At the computer, one notification names everybody, and the
icon's menu can disconnect or call each of them, or disconnect everybody. Anybody can choose any name, so the menu also
says what the server calls them. To choose "Let them in without asking" there, nobody may be connected. Whoever controls
the computer can use that menu too, and disconnect the others.

All can look at files and hear the sound, and there is one chat for everybody. Only one person at a time can talk to
whoever is at the computer. While they do, the sound is off for all.

If there is no room for you because the computer has not yet noticed that you lost the connection, your old session
makes room for the new one. Nobody else's does. Each person who is connected costs the computer some more work: about a
quarter of a processor core with a video on a 1080p screen, and next to nothing while the picture stands still.

## Chat

The speech bubble in the session's bar opens a panel for writing to whoever is at the other computer, and to everybody
who is connected to it, also while only viewing. While you are typing there, keys go to the chat and not to the other
computer. Click on the picture to go back. If the panel is closed, a new message shows up over the picture for a moment,
and a blue dot stays until you have read it.

At the computer, a small window comes up with the first message, on top but without taking the keyboard away from what
someone is doing. They can answer there, or write first with "Write to" in the menu of the CleanDesk icon. Everybody
reads what they write. If they close the window, the next message brings it back. On Linux, staying out of the way needs
XWayland, which KDE has. Without it, some desktops give the keyboard to every new window.

It is only for text of up to 2000 characters. Links can be copied, but a click does not open them. Nothing is saved, and
the chat is gone when the session ends. Those who come later do not see what was written before. Whoever controls the
computer can also type in the window there, so an answer is no proof of who wrote it.

If a message could not be shown, the panel says so, for example because a Windows computer is at its login screen. On a
computer that is locked, it is there once someone has unlocked it.

## Files

The folder in the session's bar opens a panel with the other computer's files, starting in the folder of the
user who is signed in there. Downloads go to your own Downloads folder, and "Send files here" copies to the
folder that the panel shows. Whole folders work too.

Nothing is overwritten: if a name is taken, the copy is called "photo (1).jpg". Transfers go on when you
close the panel, but stop when you disconnect. Files that were not complete by then are deleted. If a file gets shorter
while it is copied, for example because a program is writing it again, the panel says that the copy is incomplete.

A transfer stops before the disk is full, also if several run at once, so that 100 MB stay free there.

Sending files needs control of the computer. Looking at files and downloading them does not.

The viewer can reach whatever the user who is signed in can reach. On Windows, nobody being signed in means
no files. A Mac may ask at first whether CleanDesk Agent may use the Desktop, Documents and Downloads
folders.

## Sound

The speaker in the session's bar lets you hear what the other computer plays, in every mode. The arrow next to it has the
volume, which changes nothing on the other computer. It keeps playing the sound itself. The sound is off at the start of
every session, and nothing is captured until you turn it on.

This never includes a microphone. But it is everything that plays there, also the voices of others in a call. While you
[talk to the other person](#talk-to-each-other) in CleanDesk, the sound is off, because you would hear yourself. It comes
back after that.

If someone there changes the output, for example by plugging in headphones, the sound goes on. On a slow connection there
are short gaps, so that it does not fall behind the picture. If there is no sound, the viewer says why. On Linux, the
other computer has to play its sound through PipeWire, as most desktops do.

## Talk to each other

The phone in the session's bar starts a call with whoever is at the other computer, while you control it. They can also
call you, with "Call" in the menu of the CleanDesk icon. It is voice only, always with the microphone and the speakers
that each system uses by default. Nothing is recorded. Headphones are not needed: CleanDesk takes out what the microphone hears from the speakers.

The microphone at the computer only goes on after someone there has said yes to that call. It asks each time, also if
the computer lets people in without asking, or if you are always allowed. No answer within 30 seconds means no.

- While the question is open, your mouse and keyboard do nothing there, so you cannot answer it yourself. If
  their keyboard and mouse were [locked](#lock-the-other-keyboard-and-mouse), that ends, and they stay unlocked during the
  call.
- "Call" in the menu there asks the same question first, because you could have clicked on it. Then you are asked too.
- During the call, a small window in the corner of their screen shows that the microphone is on. There they can turn it
  off or hang up. To turn it on again, they have to answer the question again.
- If that window cannot be seen, for example because the screen is locked, someone has switched to another user or
  Windows asks for an administrator, the microphone is off until it can. After a minute like that, the call ends.
- The call ends with the session. If the connection is lost, that can take half a minute to notice.

You see for the whole call whether your own microphone is on, and can turn it off or hang up as well. If one side has no
microphone, or the system does not let CleanDesk use it, both are told, and the other direction still works.

Whoever controls a computer can also start other programs there, including one that records. CleanDesk cannot prevent
that.

- **Windows**: the microphone has to be allowed for desktop apps in Settings, under Privacy & security.
- **Mac**: macOS asks once whether CleanDesk Agent may use the microphone. If CleanDesk is older
  than this feature there, run `packaging/macos/install.sh` once more. The first update to a version with calls does not
  add the microphone, and a call then says so.
- **Linux**: the desktop needs XWayland, as KDE and GNOME have. Without it, no program can keep a window visible.

## Lock the other keyboard and mouse

While you control a computer, the padlock in the session's bar makes its own keyboard and mouse do nothing, so
that nobody there gets in your way. Yours keep working. It is off at the start of every session. Leaving
control or the session turns it off again, and so does a lost connection, though that can take half a minute to
notice.

Every screen there says who has locked them and how to unlock them. Whoever sits there holds Esc for 3
seconds. Only Esc on their own keyboard counts, so you can still use it in programs there. After that, you
cannot lock them again for 15 seconds, which leaves time to end the session from the CleanDesk icon.

During the lock, they can read what you write in the chat, but not answer.

If something keeps the lock or that note from working, they are unlocked, and the viewer says why. If it is
not possible at all, the padlock is crossed out, and hovering over it says the reason.

- **Windows**: Ctrl+Alt+Del unlocks them too, and so does the question for an administrator. It does not work
  on the login screen or during some fullscreen games. A touchscreen may keep working, and some games may still
  notice the mouse.
- **Mac**: it ends when a password field or the lock screen opens, because macOS hides the keyboard from us
  then. The pointer may still move, but clicks do nothing.
- **Linux**: the user there has to be in the group `input`, and the desktop needs the layer shell protocol, as
  KDE has. It ends when the screen is locked. To add the user, run `sudo usermod -aG input USER` there and
  restart the computer. Every program of that user can then read everything that is typed on that computer, so
  decide whether that is worth it. The power button keeps working.

## Shortcuts

While you control a computer, shortcuts such as Alt+Tab go there instead of to your own desktop. Tap Right
Ctrl on its own to pause that, for example to switch to another window. Tap it again, or come back to the
window, to send them again. The keyboard in the session's bar turns this off for good. It needs a viewer on
Wayland. A few shortcuts never reach any program, such as Ctrl+Alt+F1.

## Clipboard

While you control a computer, text you copy on one of the two can be pasted on the other. The viewer sends
its own text when you take control and when you come back to its window, which replaces what was copied on
the remote computer. Turn this off with the clipboard in the session's bar.

Text that a password manager marked as secret is not shared. This does not work for a viewer on X11, where
there is no such mark. Neither is anything over 1 MB.

## Development

    cargo test --workspace
    cargo clippy --workspace --all-targets
    cargo deny check advisories sources                     # known problems in dependencies
    packaging/licences/generate.py                          # after a change to Cargo.lock, needs cargo-about
    cargo run --bin cleandesk-agent -- run --test-pattern   # share a fake screen

The licences of the libraries that are built into the programs are in `THIRD-PARTY-LICENCES.txt`, which that script
writes. The programs contain it too: `cleandesk-agent licences` and `cleandesk-server licences` print it, and the viewer
shows it with "Licences" in its settings and where it asks for the server. What the script cannot find out by itself is
in `packaging/licences/notices.toml`.

`crates/viewer/tests/end_to_end.rs` runs all three parts together with a fake desktop. To support
another operating system, add a module in `crates/agent/src/desktop`.
