// SPDX-License-Identifier: GPL-2.0-or-later
// Print this host's public IP address, as reported by ifconfig.co. Task command: "@public_ip".

export async function main() {
    const r = await fetch("https://ifconfig.co/ip");
    if (!r.ok) throw new Error(`ifconfig.co answered HTTP ${r.status}`);
    print((await r.text()).trim());
}
