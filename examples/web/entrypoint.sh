#!/bin/sh
set -eu
PORT="${PORT:-8080}"
echo "Starting Boxer web server on http://0.0.0.0:${PORT} (serving /srv/www)..."
echo "Press Ctrl-A then x to stop the microVM."
exec httpd -f -v -p "0.0.0.0:${PORT}" -h /srv/www
