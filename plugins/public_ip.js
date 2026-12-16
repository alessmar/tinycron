// SPDX-License-Identifier: GPL-2.0-or-later
// Print this host's public IP address, as reported by ifconfig.co. Task command: "@public_ip".

export function main() {
    const r = http_get("https://ifconfig.co/ip");
    if (r.status !== 200) throw new Error(`ifconfig.co answered HTTP ${r.status}`);
    print(r.body.trim());
}
