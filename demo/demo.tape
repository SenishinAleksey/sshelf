# Record the README demo:  cargo build --release && vhs demo/demo.tape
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
Sleep 500ms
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
