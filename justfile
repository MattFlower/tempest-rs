default:
    @just --list

unreleased:
    #!/bin/bash
    ADDED=""
    CHANGED=""
    FIXED=""
    REMOVED=""

    for file in `find changelog.d ! -name README.md -type f`; do 
      if head -n 1 $file | grep -iq 'ADDED'; then
        ADDED+="$(tail -n +2 "$file")"
      fi 
      if head -n 1 $file | grep -iq 'CHANGED'; then
        CHANGED+="$(tail -n +2 "$file")"
      fi 
      if head -n 1 $file | grep -iq 'FIXED'; then
        FIXED+=$"$(tail -n +2 "$file")"
      fi 
      if head -n 1 $file | grep -iq 'REMOVED'; then
        REMOVED+=$"$(tail -n +2 "$file")"
      fi 
    done
    
    if [[ -n "$ADDED" ]]; then
      echo "# Added"
      echo "$ADDED"
      echo
    fi
    if [[ -n "$CHANGED " ]]; then
      echo "# Changed"
      echo "$CHANGED"
      echo
    fi
    if [[ -n "$FIXED" ]]; then
      echo "# Fixed"
      echo "$FIXED"
      echo
    fi
    if [[ -n "$REMOVED" ]]; then
      echo "# Removed"
      echo "$REMOVED"
      echo
    fi

run:
    @cargo build --release && ./target/release/tempest-app
