# Deploying gid-server

One small VPS (1 vCPU / 1 GB is plenty), Debian or Ubuntu, a DNS name
pointing at it (here `gid.example.com`). Everything below runs as root on the
server unless noted.

## 1. Binary

Build on a Linux box (or `cargo build --release -p gid-server --target x86_64-unknown-linux-gnu`
with a cross toolchain) and copy it:

    scp target/release/gid-server root@gid.example.com:/usr/local/bin/gid-server

## 2. User, data, service

    useradd --system --home /var/lib/gid-server --shell /usr/sbin/nologin gid
    install -d -o gid -g gid -m 700 /var/lib/gid-server
    cp gid-server.service /etc/systemd/system/
    systemctl daemon-reload && systemctl enable --now gid-server
    curl -s localhost:7700/healthz          # → ok

## 3. TLS in front (Caddy)

    apt install -y caddy sqlite3
    cp Caddyfile /etc/caddy/Caddyfile       # edit the host name first
    systemctl reload caddy
    curl -s https://gid.example.com/healthz # → ok

Firewall: only 22, 80, 443. Port 7700 stays on loopback.

    ufw allow 22,80,443/tcp && ufw enable

## 4. A shared project and its members

Admin commands run on the server, as the `gid` user (there is no admin API):

    sudo -u gid GID_SERVER_DATA=/var/lib/gid-server gid-server create my-project --owner potato
    sudo -u gid GID_SERVER_DATA=/var/lib/gid-server gid-server member add my-project friend
    sudo -u gid GID_SERVER_DATA=/var/lib/gid-server gid-server member list my-project
    sudo -u gid GID_SERVER_DATA=/var/lib/gid-server gid-server member remove my-project friend

Each `create` / `member add` prints the member's token **once**; only its
hash is stored. Give each person their own token (over a private channel).

In RustClaw: project → 计划 → 分享… (server `https://gid.example.com`,
project name, your token). Your friend: 新建项目 → 加入共享项目….

## 5. Backups

    cp backup.sh /usr/local/bin/gid-backup.sh
    echo '17 3 * * * root /usr/local/bin/gid-backup.sh >> /var/log/gid-backup.log 2>&1' > /etc/cron.d/gid-backup

Off-site copy, from your own machine (daily, e.g. launchd/cron):

    ./pull-backups.sh root@gid.example.com

Restore one project: stop the service, copy both `.db` files from a backup
day into `/var/lib/gid-server/<project>/`, `chown -R gid:gid`, start.

## What the server logs

Project, operation, member name, status code. Never node contents.
Ten failed tokens from one address lock it out for 15 minutes.
