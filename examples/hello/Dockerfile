FROM alpine:3.20

ENV APP_NAME=boxer-demo \
    GREETING="Hello from inside a Boxer KVM microVM!"

WORKDIR /opt/app

COPY hello.txt ./
COPY entrypoint.sh ./

RUN chmod +x /opt/app/entrypoint.sh && \
    echo "Built inside KVM on $(uname -sr)" > /opt/app/build-info.txt

ENTRYPOINT ["/opt/app/entrypoint.sh"]
