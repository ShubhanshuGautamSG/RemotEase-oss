# syntax=docker/dockerfile:1
#
# Fake "VPS" for the Task-13 e2e golden path. The SSH side is entirely real —
# a stock Ubuntu OpenSSH server, real password auth for import, real
# authorized_keys key auth post-harden, real exec channels — so the whole
# russh path (kex, auth, host-key pinning, verify_probe's second connection)
# is exercised against a genuine sshd.
#
# What a container can never provide is faked with thin marker-file shims:
# `systemctl` (no systemd in docker) and `ufw` (no kernel netfilter). Every
# other recipe command — useradd, install, printf, chmod, dpkg-query,
# apt-get no-ops — runs the real binary. `curl` is real too: the dev.setup
# e2e stages a fixture tarball on the box and the install script's on-box
# `curl -fsSL file://…` reads it — no code-server release is downloaded.
FROM ubuntu:24.04

RUN apt-get update \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      openssh-server sudo fail2ban unattended-upgrades \
      curl \
 && rm -rf /var/lib/apt/lists/* \
 && ssh-keygen -A \
 && mkdir -p /run/sshd /run/fake-systemd

# Import path: root may log in with a password. Named `zz-` so the recipe's
# `99-remotease.conf` lockout (first-obtained-value wins in sshd config)
# genuinely overrides it, exactly as on a real box.
RUN printf 'PermitRootLogin yes\nPasswordAuthentication yes\n' \
    > /etc/ssh/sshd_config.d/zz-remotease-e2e.conf

# systemctl stand-in: unit state is a marker file under /run/fake-systemd.
# Covers what the ubuntu-harden recipe calls: `is-active --quiet <unit>`,
# `enable --now <unit>`, `reload <unit>` — anything else is a no-op success.
RUN <<'EOF'
cat > /usr/local/bin/systemctl <<'SH'
#!/bin/sh
state_dir=/run/fake-systemd
mkdir -p "$state_dir"
cmd=$1
shift
unit=
for arg do unit=$arg; done
case "$cmd" in
  is-active)
    [ -f "$state_dir/$unit" ] && exit 0 || exit 1
    ;;
  enable|start)
    [ -n "$unit" ] && : > "$state_dir/$unit"
    exit 0
    ;;
  disable|stop)
    rm -f "$state_dir/$unit"
    exit 0
    ;;
  *)
    exit 0
    ;;
esac
SH
chmod +x /usr/local/bin/systemctl

# ufw stand-in: `status` reports active only after `--force enable` ran.
cat > /usr/local/bin/ufw <<'SH'
#!/bin/sh
state_dir=/run/fake-systemd
mkdir -p "$state_dir"
status=0
enable=0
for arg do
  [ "$arg" = "status" ] && status=1
  [ "$arg" = "enable" ] && enable=1
done
if [ "$status" = 1 ]; then
  if [ -f "$state_dir/ufw-active" ]; then
    echo "Status: active"
  else
    echo "Status: inactive"
  fi
  exit 0
fi
if [ "$enable" = 1 ]; then
  : > "$state_dir/ufw-active"
  echo "Firewall is active and enabled on system startup"
fi
exit 0
SH
chmod +x /usr/local/bin/ufw
EOF

# Root password comes from ROOT_PASSWORD at `docker run` (never baked into
# the image), then sshd runs in the foreground with logs on stderr so
# `docker logs` shows them.
EXPOSE 22
CMD ["/bin/sh", "-c", "echo \"root:${ROOT_PASSWORD:-remotease-e2e}\" | chpasswd && exec /usr/sbin/sshd -D -e"]
