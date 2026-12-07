#!/usr/bin/env bash
# Report the furthest OpenSSH client milestone observed with -v. The timeout
# wrapper and test outcome are recorded separately; this does not assign a cause.
startup_ssh_stage() {
  local stderr_path=$1 result=$2
  if [[ $result == success ]]; then
    printf '%s\n' completed
    return
  fi
  if [[ ! -s $stderr_path ]]; then
    printf '%s\n' unknown
    return
  fi

  # OpenSSH's client diagnostics can contain hosts, paths and fingerprints.
  # Only print a literal label, never the line or any matched text.
  LC_ALL=C awk '
    /^debug1: Connection established\.$/ { if (stage < 1) stage = 1 }
    /^debug1: Remote protocol version [0-9]+\.[0-9]+, remote software version / { if (stage < 2) stage = 2 }
    /^debug1: Host .* is known and matches the .* host key\.$/ { if (stage < 3) stage = 3 }
    /^debug1: SSH2_MSG_NEWKEYS received$/ { if (stage < 4) stage = 4 }
    /^(debug1: )?Authenticated to .* using "[^"]+"\.$/ { if (stage < 5) stage = 5 }
    /^debug1: Sending command: / { stage = 6 }
    END {
      if (stage == 6) print "command_send_started"
      else if (stage == 5) print "authenticated"
      else if (stage == 4) print "key_exchange_complete"
      else if (stage == 3) print "host_key_verified"
      else if (stage == 2) print "remote_protocol_seen"
      else if (stage == 1) print "tcp_connected"
      else print "unknown"
    }
  ' < "$stderr_path"
}
