# Sandbox for recording the demo: a throwaway HOME with a sample ssh config
# and sshelf metadata, so the recording never touches or shows real data.
# Source it from the repository root: `source demo/setup.sh`.

DEMO=/tmp/sshelf-demo
rm -rf "${DEMO:?}"
mkdir -p "$DEMO/.ssh/conf.d" "$DEMO/.local/share/sshelf"
chmod 700 "$DEMO/.ssh"

export PATH="$PWD/target/release:$PATH"
export HOME="$DEMO"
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
