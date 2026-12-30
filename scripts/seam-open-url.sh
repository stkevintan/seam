#!/usr/bin/env sh
# Helper wrapper for BROWSER / xdg-open inside a Seam remote session.
# Routes http(s) links to the local seam-client browser by default, keeping
# localhost and configured --remote-url-domain patterns in the remote browser.
exec seam-server --open-url "$@"
