FROM busybox:1.36

ENV PORT=8080 \
    SITE_TITLE="Boxer MicroVM Web Server"

WORKDIR /srv/www

COPY www/ ./
COPY entrypoint.sh /opt/web/entrypoint.sh

RUN chmod +x /opt/web/entrypoint.sh /srv/www/cgi-bin/info && \
    printf '{"kernel":"%s","built_at":"%s","arch":"%s"}\n' \
      "$(uname -sr)" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$(uname -m)" \
      > /srv/www/build-meta.json

EXPOSE 8080
ENTRYPOINT ["/opt/web/entrypoint.sh"]
