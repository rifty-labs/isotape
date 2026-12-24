# A machine of a user: Node and the package managers, no compiler, no Python, no Rust. Everything that needs the network
# happens here. The tests then run without one.
ARG BASE NODE
FROM ${NODE} AS node
# The script of pnpm itself puts its program for this system in place.
RUN npm install --global --prefix /opt/pnpm pnpm@12.30.1 \
 && npm install --global --ignore-scripts --prefix /opt/yarn4 @yarnpkg/cli-dist@4.19.0
FROM ${BASE}
# For the node images this changes nothing. Others get the same Node, built by the Node project.
COPY --from=node /usr/local/bin /usr/local/bin
COPY --from=node /usr/local/lib/node_modules /usr/local/lib/node_modules
COPY --from=node /opt /opt
# On Alpine, what people add there for programs that need glibc. It puts a file where glibc has its loader.
RUN ! command -v apk || apk add --no-cache gcompat
USER 1000:1000
ENV HOME=/tmp
WORKDIR /tmp
