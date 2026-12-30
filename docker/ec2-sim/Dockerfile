# EC2 stand-in for TermFlow E2E tests: OpenSSH server + real tmux.
# Build:  docker build -t deckterm-ec2-sim docker/ec2-sim
# Run:    see scripts/e2e-docker.sh
FROM ubuntu:24.04

RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        openssh-server tmux ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && (id -u ubuntu >/dev/null 2>&1 || useradd -m -s /bin/bash ubuntu) \
    && echo 'ubuntu:secret' | chpasswd \
    && mkdir -p /run/sshd \
    && ssh-keygen -A

COPY sshd_config /etc/ssh/sshd_config

EXPOSE 22
CMD ["/usr/sbin/sshd", "-D", "-e"]
