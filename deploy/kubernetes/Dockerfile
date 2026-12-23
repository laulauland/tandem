# The bench stages the Linux release binary, its loader, libraries and CA bundle.
FROM scratch
COPY rootfs/ /
# jj looks up the operation user by uid.
COPY <<EOF /etc/passwd
tandem:x:10001:10001:Tandem:/cache:/sbin/nologin
EOF
USER 10001:10001
ENTRYPOINT ["/tandem"]
