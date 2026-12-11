# Run a script under watchexec, restarting on save. `--stop-signal=SIGKILL`
# + `--wrap-process=session` guarantee the ENTIRE process tree of the old run
# (cargo, oxide-fw-cli build/start, backgrounded servers) is dead before the new
# run starts. Without this, bash does not forward SIGTERM to its children, the
# backgrounded `oxide start` orphans and keeps running, and two runs
# overlap — colliding on shared roots, the redb CAS lock, and the git index.
wr:
    watchexec -w ./wr.sh --clear -r  "./wr.sh"
wr1:
    watchexec -w ./wr1.sh --clear -r  "./wr1.sh"

# §V2-C01: the release recipe compiles the landed native framework
# compilers in (default dev builds keep them off — fast compile).
release-build:
    cargo build --release -p oxide-fw-cli --features native-solid,native-vue,native-svelte-rsvelte,native-react-compiler
