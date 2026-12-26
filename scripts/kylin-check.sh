#!/bin/sh
# Reports what s3-sealed-sync needs to know about a Linux desktop.
# Changes no settings or files and prints no user or computer name.
# Run it as your normal user, from a terminal on the desktop (not SSH, not sudo).

have() { command -v "$1" >/dev/null 2>&1; }
show() { printf '%-26s %s\n' "$1:" "${2:-unknown}"; }

echo "== System"
show "OS" "$(. /etc/os-release 2>/dev/null && echo "$PRETTY_NAME")"
show "Processor" "$(uname -m)"
show "Kernel" "$(uname -r)"
show "glibc" "$(ldd --version 2>&1 | head -n 1)"
show "Memory page size" "$(getconf PAGESIZE 2>/dev/null)"
show "Watched folders limit" "$(cat /proc/sys/fs/inotify/max_user_watches 2>/dev/null)"

echo
echo "== Desktop session"
show "Desktop" "$XDG_CURRENT_DESKTOP"
show "Session type" "$XDG_SESSION_TYPE"
if have xdg-open; then show "Open web page (xdg-open)" "yes"; else show "Open web page (xdg-open)" "no"; fi

echo
echo "== Start at login"
if have systemctl; then
    show "systemd" "$(systemctl --version 2>/dev/null | head -n 1)"
    show "User services" "$(systemctl --user is-system-running 2>&1 | head -n 1)"
else
    show "systemd" "not found"
fi

echo
echo "== Password store"
secrets=org.freedesktop.secrets
bus() {
    dbus-send --session --print-reply --reply-timeout=5000 \
        --dest=org.freedesktop.DBus / "org.freedesktop.DBus.$1" 2>/dev/null
}
if [ -z "$DBUS_SESSION_BUS_ADDRESS" ]; then
    show "Session bus" "not available: run this from a desktop terminal"
elif ! have dbus-send; then
    show "Session bus" "dbus-send not found, cannot check"
elif ! bus ListNames >/dev/null; then
    show "Session bus" "does not answer"
else
    show "Session bus" "yes"
    if bus ListNames | grep -q "\"$secrets\""; then
        show "Password store" "running"
    elif bus ListActivatableNames | grep -q "\"$secrets\""; then
        show "Password store" "installed, starts when needed"
    else
        show "Password store" "not found"
    fi
    reply=$(dbus-send --session --print-reply --reply-timeout=5000 --dest=$secrets \
        /org/freedesktop/secrets org.freedesktop.Secret.Service.ReadAlias string:default 2>&1)
    path=$(printf '%s\n' "$reply" | sed -n 's/.*object path "\(.*\)".*/\1/p')
    case $path in
        "") show "Default keyring" "no answer" ;;
        /) show "Default keyring" "none set up" ;;
        *)
            locked=$(dbus-send --session --print-reply --reply-timeout=5000 --dest=$secrets "$path" \
                org.freedesktop.DBus.Properties.Get \
                string:org.freedesktop.Secret.Collection string:Locked 2>/dev/null |
                sed -n 's/.*boolean //p')
            show "Default keyring" "found, locked: ${locked:-unknown}"
            ;;
    esac
fi
