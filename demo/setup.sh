# Sandbox for recording the demo: a throwaway HOME with a sample ssh config
# and sshelf metadata, so the recording never touches or shows real data.
# Source it from the repository root: `source demo/setup.sh`.
#
# The file manager gets a real server: an sshd on 127.0.0.1 with its own keys,
# which `demo_stop` (or leaving the shell) ends. Needs OpenSSH's sshd and Linux.

DEMO=/tmp/sshelf-demo
DEMO_PORT=22987
demo_stop() {
    [ -f "$DEMO/sshd/pid" ] && kill "$(cat "$DEMO/sshd/pid")" 2>/dev/null
    rm -rf "${DEMO:?}/site" "${DEMO:?}/server" # the copied video is 1.5 GB
}
demo_stop
rm -rf "${DEMO:?}"
mkdir -p "$DEMO/.ssh/conf.d" "$DEMO/.local/share/sshelf"
chmod 700 "$DEMO/.ssh"

export PATH="$PWD/target/release:$PATH"
export HOME="$DEMO"
# No agent and no clipboard of the real session
unset SSH_AUTH_SOCK WAYLAND_DISPLAY DISPLAY TMUX
unset XDG_CONFIG_HOME XDG_DATA_HOME XDG_STATE_HOME LANGUAGE LC_ALL LC_MESSAGES
export LANG=en_US.UTF-8
export PS1='$ '
cd "$DEMO"

cat > .ssh/demo_config <<CFG
# Team servers live in their own file
Include $DEMO/.ssh/conf.d/*.conf

Host bastion
    HostName 127.0.0.1
    User ops

Host prod-web web
    HostName 127.0.0.1
    User deploy
    LocalForward 8080 localhost:80

Host prod-db
    HostName 10.20.0.15
    User postgres
    ProxyJump bastion
    LocalForward 5432 localhost:5432

Host staging-api
    HostName 192.0.2.30
    User deploy
    Port 2222

Host homelab
    HostName 127.0.0.1
    User pi

Host *.internal
    ForwardAgent no

# Defaults for everything
Host *
    ServerAliveInterval 30
    AddKeysToAgent yes
CFG

cat > .ssh/conf.d/team.conf <<CFG
Host github
    HostName github.com
    User git
    IdentitiesOnly yes

Host gitlab
    HostName gitlab.com
    User git
CFG

now=$(date +%s)
cat > .local/share/sshelf/meta.json <<JSON
{
  "hosts": {
    "prod-web": { "group": "work/prod", "tags": ["web", "eu"], "pinned": true,
                  "last_connected": $((now - 1500)), "connect_count": 42 },
    "prod-db": { "group": "work/prod", "tags": ["db", "eu"], "note": "Primary PostgreSQL",
                 "last_connected": $((now - 86400 * 2)), "connect_count": 17 },
    "bastion": { "group": "work/prod", "tags": ["jump"],
                 "last_connected": $((now - 3600 * 5)), "connect_count": 30 },
    "staging-api": { "group": "work/staging", "tags": ["api"],
                     "last_connected": $((now - 86400 * 9)), "connect_count": 6 },
    "homelab": { "group": "personal", "tags": ["pi"], "note": "Raspberry Pi in the closet",
                 "last_connected": $((now - 86400 * 30)), "connect_count": 3 }
  },
  "ui": { "sort": "Name", "reverse": false, "collapsed": [] }
}
JSON

# Files of the two panels
mkdir -p site/css site/img server/www/css server/www/logs
echo '<h1>Hello, new site</h1>' > site/index.html
echo '<h1>About</h1>' > site/about.html
echo 'body { margin: 0 }' > site/css/main.css
echo 'nav { display: flex }' > site/css/nav.css
head -c 48000 /dev/zero > site/img/logo.png
head -c 310000 /dev/zero > site/img/hero.jpg
truncate -s 1500M site/video.mp4
echo '<h1>Hello</h1>' > server/www/index.html
echo 'User-agent: *' > server/www/robots.txt
echo 'body { margin: 8px }' > server/www/css/old.css
head -c 91000 /dev/zero > server/www/logs/access.log
head -c 7300 /dev/zero > server/www/logs/error.log
touch -d '3 weeks ago' server/www/index.html server/www/robots.txt server/www/css/old.css server/www/css

# The server. It shows server/ as /srv where unprivileged user namespaces work.
mkdir -p sshd bin
ssh-keygen -q -t ed25519 -N '' -f sshd/host_key
ssh-keygen -q -t ed25519 -N '' -f sshd/user_key
for f in /usr/lib/ssh/sftp-server /usr/lib/openssh/sftp-server /usr/libexec/openssh/sftp-server; do
    [ -x "$f" ] && SFTP_SERVER=$f
done
cat > bin/sftp-server <<SH
#!/bin/sh
unshare -rm mount --bind $DEMO/server /srv 2>/dev/null &&
    exec unshare -rm sh -c 'mount --bind $DEMO/server /srv && exec $SFTP_SERVER -d /srv/www'
exec $SFTP_SERVER -d $DEMO/server/www
SH
cat > sshd/config <<CFG
ListenAddress 127.0.0.1
Port $DEMO_PORT
HostKey $DEMO/sshd/host_key
AuthorizedKeysFile $DEMO/sshd/user_key.pub
PidFile $DEMO/sshd/pid
PasswordAuthentication no
KbdInteractiveAuthentication no
StrictModes no
Subsystem sftp $DEMO/bin/sftp-server
CFG
echo "[127.0.0.1]:$DEMO_PORT $(cat sshd/host_key.pub)" > sshd/known_hosts

# Connections to prod-web go to that server. `ssh -G` does not, so that the
# details show the sample config and not your user name.
cat > bin/ssh <<SH
#!/bin/sh
case " \$* " in
    *" -G "*) ;;
    *" prod-web "*)
        exec $(command -v ssh) -l $(id -un) -p $DEMO_PORT -i $DEMO/sshd/user_key \\
            -o IdentitiesOnly=yes -o IdentityAgent=none \\
            -o UserKnownHostsFile=$DEMO/sshd/known_hosts "\$@" ;;
esac
exec $(command -v ssh) "\$@"
SH
chmod +x bin/ssh bin/sftp-server
export PATH="$DEMO/bin:$PATH"
"$(command -v sshd || echo /usr/sbin/sshd)" -f sshd/config
trap demo_stop EXIT
cd site
