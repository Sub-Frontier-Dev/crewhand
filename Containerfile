# The image of a release: the program with what it needs to run a worker. The release workflow
# builds it from a folder that holds the built program.
FROM registry.fedoraproject.org/fedora-minimal:45
# bubblewrap is the sandbox of each command, and git finds the root of a project and its ignored files.
RUN microdnf -y install --setopt=install_weak_deps=0 bubblewrap git-core ca-certificates && microdnf clean all
COPY crewhand /usr/local/bin/crewhand
ENTRYPOINT ["/usr/local/bin/crewhand"]
