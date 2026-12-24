# Record the README demo:  cargo build --release && vhs demo/demo.tape
# Takes about two minutes; needs ttyd, ffmpeg and OpenSSH's sshd.
# Runs in a throwaway HOME (see demo/setup.sh); your own ~/.ssh is untouched.

Output demo/demo.gif

Set Shell "bash"
Set FontFamily "JetBrains Mono"
Set FontSize 15
Set Width 1380
Set Height 720
Set Padding 12
Set WindowBar Colorful
Set Theme "Builtin Dark"
Set TypingSpeed 70ms
Set Framerate 24

Hide
Type "source demo/setup.sh; clear" Enter
Sleep 1.5s
Show

Type "sshelf -F ~/.ssh/demo_config" Sleep 400ms Enter
Sleep 2.5s

# Browse hosts: details, reachability, jump hosts, inherited settings
Down Sleep 1.8s
Down@150ms 6 Sleep 2.5s
Down@150ms 3 Sleep 1.5s

# Fuzzy search
Type "/" Sleep 300ms Type "stag" Sleep 1.5s
Escape Sleep 600ms

# File manager: mark files, copy them to the server, answer a question
PageUp Down Sleep 800ms
Type "x" Sleep 2s
Down Sleep 400ms
Space@300ms 5 Sleep 800ms
Type "c" Sleep 1.8s
Type "Q" Sleep 1.8s
Enter Sleep 2s
Type "o" Sleep 2.5s
Escape Sleep 1.5s
# On the server: new folder, delete an old one
Tab Sleep 500ms
Type "n" Sleep 400ms Type "releases" Sleep 400ms Enter Sleep 1.2s
Up Sleep 600ms
Type "d" Sleep 2.2s
Type "y" Sleep 1.8s
Type "q" Sleep 1s

# Help
Type "?" Sleep 2.5s
Escape Sleep 500ms

# Add a host
Type "a" Sleep 600ms
Type "new-box" Tab
Type "10.0.0.42" Tab
Type "deploy" Tab Tab Tab
Type "work/staging" Tab
Type "api, eu" Sleep 600ms
Ctrl+Right Sleep 1.2s
Ctrl+S Sleep 2.5s

# Themes
Type "T" Sleep 1.5s
Type "T" Sleep 1.5s
Type "T" Sleep 800ms

Type "q" Sleep 600ms

# Same app, Russian interface
Type "sshelf -F ~/.ssh/demo_config --lang ru" Sleep 400ms Enter
Sleep 2.5s
Type "?" Sleep 2s
Escape Sleep 400ms
Type "q" Sleep 800ms

Hide
Type "demo_stop" Enter
Sleep 300ms
