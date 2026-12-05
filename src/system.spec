# Asta's system spec: what this machine runs. Change it (or anything in /src),
# then:  gen build -m "what was asked for" && gen switch
#
#   component NAME PACKAGE BINARY       a program built from /src
#   service NAME exec PROGRAM [ARGS]    a daemon, kept running by svc
#   service NAME restart always|on-failure|never
#   service NAME health PROGRAM [ARGS]  exits 0 when the service is healthy
#   check PROGRAM [ARGS]                must pass for a generation to be kept
#
# init, the console session (asta), gen and svc are the trusted core: they're
# in the boot image, not here.

component asta-cli   asta-cli   asta-cli
component compositor compositor asta-compositor
component term       term       asta-term
component calc       calc       asta-calc
component hello      hello      asta-hello
component probe      probe      asta-probe
component world      world      asta-world
component doom       doom       asta-doom

service probe exec /current/bin/asta-probe --serve
service probe restart always

check /current/bin/asta-probe --check
