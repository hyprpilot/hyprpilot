#!/bin/sh
# A stand-in vendor CLI, so the smoke test needs no model, no network and
# no credentials. Emits a claude-shaped terminal event and exits with the
# code named by STUB_EXIT (default 0).
prompt=$(cat)
resumes=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --resume)
            [ "$2" = stub-session-1 ] || exit 2
            resumes=$((resumes + 1))
            shift
            ;;
        --resume=*|-r|--continue|-c) exit 2 ;;
    esac
    shift
done
case "$prompt:$resumes" in
    go:0) answer="STUB OK" ;;
    again:1) answer="RESUMED" ;;
    *) exit 2 ;;
esac
sleep "${STUB_SLEEP:-0}"
printf '{"type":"system","subtype":"init","session_id":"stub-session-1"}\n'
printf '{"type":"result","subtype":"success","result":"%s"}\n' "$answer"
exit "${STUB_EXIT:-0}"
