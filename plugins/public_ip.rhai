// SPDX-License-Identifier: GPL-2.0-or-later
// Print this host's public IP address, as reported by ifconfig.co. Task command: "@public_ip".

fn main() {
    let r = http_get("https://ifconfig.co/ip");
    if r.status != 200 {
        throw "ifconfig.co answered HTTP " + r.status;
    }
    let ip = r.body;
    ip.trim();
    print(ip);
}
