#!/usr/bin/bash
# Seed smoke test, run inside the VM from the seed itself (/usr).
# Prints "ok NAME" or "FAIL NAME: reason" per check; the host grades the lines.
set -u
export PATH=/usr/bin HOME=/tmp/smoke-home LC_ALL=C
mkdir -p "$HOME" && cd "$HOME" || exit 1
fails=0
check() {  # check NAME COMMAND...
  local name=$1; shift
  local out
  if out=$("$@" 2>&1); then
    echo "ok $name"
  else
    echo "FAIL $name: $(printf '%s' "$out" | tail -3 | tr '\n' ' ')"
    fails=$((fails + 1))
  fi
}

check bash      bash -c 'echo "${BASH_VERSION}" | grep -q "^5\."'
check coreutils sh -c 'ls / >/dev/null && sort --version >/dev/null && date >/dev/null'

cat > hello.c <<'EOF'
#include <stdio.h>
int main(void) { puts("hello from the seed"); return 0; }
EOF
check gcc        sh -c 'gcc -O2 -o hello hello.c && ./hello | grep -q "hello from the seed"'
check gcc-static sh -c 'gcc -static -o hello-static hello.c && ./hello-static | grep -q seed'

cat > threads.cpp <<'EOF'
#include <iostream>
#include <thread>
#include <vector>
// Deep recursion on a non-main thread: crashes with musl's default 128 KB
// thread stack unless the seed compiler set a bigger default (2 MB).
static int deep(int n) { volatile char pad[1024]; pad[0] = (char)n; return n == 0 ? pad[0] : deep(n - 1) + 1; }
int main() {
  std::vector<int> r(4);
  std::vector<std::thread> ts;
  for (int i = 0; i < 4; i++) ts.emplace_back([&r, i] { r[i] = deep(1000); });
  for (auto &t : ts) t.join();
  std::cout << "threads " << r[0] + r[1] + r[2] + r[3] << std::endl;
}
EOF
check g++-threads sh -c 'g++ -O0 -pthread -o threads threads.cpp && ./threads | grep -q "threads 4000"'

check make sh -c 'printf "all:\n\t@echo made\n" > Makefile && make | grep -q made'

cat > hello.rs <<'EOF'
fn main() { println!("hello from rust {}", std::thread::spawn(|| 21 * 2).join().unwrap()); }
EOF
check rustc sh -c 'rustc -O -o hello-rs hello.rs && ./hello-rs | grep -q "hello from rust 42"'
check cargo cargo --version

check git sh -c 'git init -q repo && cd repo && git config user.email a@b && git config user.name t &&
  echo hi > f && git add f && git commit -qm first && git log --oneline | grep -q first'
check curl sh -c 'curl --version | grep -qi mbedtls'
check keyproxy-health sh -c 'curl -fsS --max-time 10 http://10.0.2.100:8080/health | grep -q ok'

check compression sh -c 'seq 1 100000 > n && gzip -k n && xz -k n && zstd -q -k n &&
  gzip -dc n.gz | cmp - n && xz -dc n.xz | cmp - n && zstd -dcq n.zst | cmp - n &&
  tar -cf t.tar n && tar -tf t.tar | grep -qx n'
check text-tools sh -c 'echo "a b" | sed s/a/x/ | grep -q "x b" && echo "1 2" | gawk "{print \$1+\$2}" | grep -qx 3 &&
  find . -name n | grep -q n && diff n n && printf "1\n" | patch --version >/dev/null && less --version >/dev/null'
check gdb sh -c 'gdb -batch -ex "file ./hello" -ex "info functions main" | grep -q main'
check strace sh -c 'strace -f -o /dev/null ./hello >/dev/null'
check perl perl -e 'exit($] >= 5.040 ? 0 : 1)'
check kernel-build-tools sh -c 'flex --version && bison --version && echo "2+2" | bc | grep -qx 4 && m4 --version && cpio --version'
check disk-tools sh -c 'sfdisk --version && mkfs.ext4 -V && mkfs.vfat --help && losetup --version && blkid --version'
check timezones sh -c 'TZ=Australia/Sydney date >/dev/null && [ "$(TZ=Australia/Sydney date -d @0 +%H)" = 10 ]'
check ssh-pq-kex sh -c 'ssh -Q kex | grep -qx mlkem768x25519-sha256'
check ssh-pq-sign sh -c 'ssh-keygen -q -t mldsa44-ed25519 -N "" -C t -f pq && echo signed-data > d &&
  ssh-keygen -Y sign -n asta-test -f pq d && echo "t namespaces=\"asta-test\" $(cat pq.pub)" > signers &&
  ssh-keygen -Y verify -f signers -I t -n asta-test -s d.sig < d && echo tampered > d &&
  ! ssh-keygen -Y verify -f signers -I t -n asta-test -s d.sig < d'
# Claude Code isn't in Asta's images (downloaded at first boot); check it only where it is.
if [ -x /usr/bin/claude ]; then check claude-code sh -c 'claude --version | grep -q "Claude Code"'; fi
check openssl    sh -c 'openssl version | grep -q "^OpenSSL 3\.5" && echo hi | openssl dgst -sha256 >/dev/null && openssl list -signature-algorithms | grep -qi "ml-dsa"'
check wifi-tools sh -c 'wpa_supplicant -v | grep -q "v2\.12" && wpa_passphrase HomeNet MySecretPass | grep -q "psk=" && wpa_cli -v | grep -q "v2\.12"'
check fonts      sh -c 'test -s /usr/share/fonts/dejavu/DejaVuSansMono.ttf && test -s /usr/share/fonts/dejavu/DejaVuSans.ttf' 

echo "seed smoke: $fails failed"
exit "$fails"
