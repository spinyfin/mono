import Foundation

enum CIWorkerFixture {
    static let runbookID = "ci-worker-horza"

    private struct RawHostStep {
        let code: String
        let section: String
        let title: String
        let who: StepActor
        let instruction: String
        let command: String?
        let link: StepLink?
        let checkDescription: String
        let passObservation: String
        let uncheckableReason: String?
        let externalApproval: ApprovalProposal?
    }

    static let definition: RunbookDefinition = {
        let rawSteps: [RawHostStep] = [
            RawHostStep(
                code: "A0", section: "A. At the machine & Azure VM",
                title: "Prepare laptop tools and fleet access",
                who: .owner(whereLabel: "on laptop"),
                instruction: "Confirm ssh, ssh-copy-id, gh, bk, jq, python3, bazel, and ~/.ssh/home_id_ed25519 are available on the laptop, and that headcrash and anaplian answer over SSH.",
                command: "for tool in ssh ssh-copy-id gh bk jq python3 bazel; do command -v \"$tool\"; done && gh auth status",
                link: nil,
                checkDescription: "Local read-only check of CLI binaries, SSH public key, and gh/bk auth status.",
                passObservation: "All 7 CLI tools present; ~/.ssh/home_id_ed25519.pub loaded; headcrash reachable.",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "A16", section: "A. At the machine & Azure VM",
                title: "Check Azure Boss subscription, Spot quota, and existing resources",
                who: .either(whereLabel: "Azure CLI"),
                instruction: "Read-only preflight in Azure subscription \"Boss\" (eastus): verify 32 free lowPriorityCores for Standard_F32ads_v7 and confirm ci-spot-horza does not collide.",
                command: "az vm list-usage --location eastus --subscription Boss -o table",
                link: StepLink(label: "Azure Linux VM Pricing", url: "https://azure.microsoft.com/en-us/pricing/details/virtual-machines/linux/"),
                checkDescription: "Azure CLI read-only query against subscription Boss in eastus.",
                passObservation: "Subscription Boss Enabled · Spot vCPUs in eastus: 0 used of 32 · Standard_F32ads_v7 available.",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "A17", section: "A. At the machine & Azure VM",
                title: "Create horza's resource group ci-spot-horza and monthly cost alert",
                who: .either(whereLabel: "Azure CLI"),
                instruction: "Create resource group ci-spot-horza tagged ci-host=horza and attach a monthly consumption budget alert at 50%, 80%, and 100% (alerts do not auto-stop VMs).",
                command: """
                HOST='horza' BUDGET_AMOUNT='' BUDGET_EMAIL=''
                az group create --subscription Boss --name "ci-spot-$HOST" --location eastus --tags purpose=ci-spot-worker "ci-host=$HOST"
                """,
                link: StepLink(label: "Azure Budget Docs", url: "https://learn.microsoft.com/en-us/azure/cost-management-billing/costs/tutorial-acm-create-budgets"),
                checkDescription: "Azure CLI GET group ci-spot-horza and budget ci-spot-horza-monthly.",
                passObservation: "Resource group ci-spot-horza exists (ci-host=horza) with 3 active email budget thresholds.",
                uncheckableReason: nil,
                externalApproval: ApprovalProposal(
                    summaryTitle: "Create Azure resource group ci-spot-horza and budget alert",
                    serviceWhere: "Azure · subscription Boss (eastus)",
                    changesInPlainWords: [
                        "Create resource group ci-spot-horza in eastus tagged purpose=ci-spot-worker, ci-host=horza.",
                        "Create monthly cost alert ci-spot-horza-monthly sending threshold notifications at 50%, 80%, and 100%."
                    ],
                    safetyAndUndo: "Resource groups and budget alerts carry $0 Azure charge and can be deleted with az group delete.",
                    exactRequests: ["az group create --subscription Boss -n ci-spot-horza -l eastus", "az consumption budget create-with-rg -g ci-spot-horza -n ci-spot-horza-monthly"]
                )
            ),
            RawHostStep(
                code: "A18", section: "A. At the machine & Azure VM",
                title: "Review plan, get approval, and create Spot VM horza",
                who: .agent,
                instruction: "First step that incurs cloud spend (~$0.51/hr Spot compute + ~$13/mo 128 GiB OS SSD and static outbound IP). Creates Standard_F32ads_v7 Ubuntu 26.04 VM with Deallocate eviction and zero inbound NSG allow rules.",
                command: """
                CONFIRM='<approval-phrase>'
                az vm create --subscription Boss -g ci-spot-horza -n horza --size Standard_F32ads_v7 --priority Spot --eviction-policy Deallocate
                """,
                link: StepLink(label: "Azure Default Outbound Access", url: "https://learn.microsoft.com/en-us/azure/virtual-network/ip-services/default-outbound-access"),
                checkDescription: "Azure CLI GET vm horza verifying Standard_F32ads_v7, Spot Deallocate, NVMe controller, 0 inbound NSG rules.",
                passObservation: "VM horza provisioned (Standard_F32ads_v7, Spot/Deallocate, 128 GiB OS SSD, 0 inbound NSG rules, no managed identity).",
                uncheckableReason: nil,
                externalApproval: ApprovalProposal(
                    summaryTitle: "Create paid Azure Spot VM horza (Standard_F32ads_v7)",
                    serviceWhere: "Azure · subscription Boss · resource group ci-spot-horza (eastus)",
                    changesInPlainWords: [
                        "Create network horza-vnet, deny-all-inbound security group horza-nsg, and static outbound IPv4 horza-ip (~$0.005/hr).",
                        "Create 128 GiB Standard SSD OS disk horza-os (~$9.60/month even while deallocated).",
                        "Start Spot VM horza (Standard_F32ads_v7, 32 vCPUs, 128 GiB RAM, Ubuntu 26.04 LTS, Deallocate eviction, ~USD 0.51/hr while running)."
                    ],
                    safetyAndUndo: "Deallocate horza (step E10) to stop hourly VM compute charges, or delete ci-spot-horza (N10) to stop disk and IP charges completely.",
                    exactRequests: [
                        "az network nsg/vnet/public-ip/nic create --subscription Boss -g ci-spot-horza",
                        "az vm create --subscription Boss -g ci-spot-horza -n horza --size Standard_F32ads_v7 --priority Spot --eviction-policy Deallocate --max-price -1"
                    ]
                )
            ),
            RawHostStep(
                code: "A19", section: "A. At the machine & Azure VM",
                title: "Join horza to Tailscale via Azure Run Command without opening SSH",
                who: .owner(whereLabel: "browser + laptop"),
                instruction: "Run Azure Run Command to install Tailscale inside horza and print a one-time login URL; approve that URL in your browser so no reusable auth key ever touches logs.",
                command: "az vm run-command invoke --subscription Boss -g ci-spot-horza -n horza --command-id RunShellScript",
                link: StepLink(label: "Tailscale Machines Console", url: "https://login.tailscale.com/admin/machines"),
                checkDescription: "Tailscale status lookup confirming node horza is online on the tailnet.",
                passObservation: "Tailscale peer horza (100.104.28.19) online, Linux 6.14, owned by brianduff.",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "A20", section: "A. At the machine & Azure VM",
                title: "Verify new VM horza against the security contract",
                who: .agent,
                instruction: "Confirm SSH succeeds over Tailscale and times out over the public IP (proving DenyAllInBound blocks the internet), with zero managed identities attached.",
                command: "ssh -o BatchMode=yes bduff@horza 'hostname && uname -m'",
                link: nil,
                checkDescription: "Azure NSG rule inspection + public-IP timeout probe + Tailscale SSH handshake.",
                passObservation: "0 inbound allow rules on horza-nsg; public TCP 22 timed out as required; Tailscale SSH answered horza x86_64.",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "A15", section: "A. At the machine & Azure VM",
                title: "Confirm Spot rollout prerequisites and single-before-dual order",
                who: .owner(whereLabel: "review"),
                instruction: "Confirm horza will not be added to release/hosts.json static hosts, NL_HEALTH_EXPECTED_WORKERS, or Buildkite agents, and that balveda waits until horza completes L10 soak.",
                command: nil,
                link: nil,
                checkDescription: "Checks release/hosts.json and prometheus.yml to verify horza is absent from static non-ephemeral lists.",
                passObservation: "horza absent from static release/hosts.json and NL_HEALTH_EXPECTED_WORKERS; balveda not created.",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "B7", section: "B. SSH access and hand-off",
                title: "Add horza to local ~/.ssh/config and wait for cloud-init",
                who: .either(whereLabel: "on laptop"),
                instruction: "Write managed SSH entry for horza (User bduff, IdentityFile ~/.ssh/home_id_ed25519) over its Tailscale address and wait for cloud-init status --wait.",
                command: "ssh horza 'cloud-init status --wait'",
                link: nil,
                checkDescription: "Checks ~/.ssh/config host entry and remote cloud-init status.",
                passObservation: "Managed ~/.ssh/config block present for horza; cloud-init status: done.",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "B3", section: "B. SSH access and hand-off",
                title: "Confirm passwordless SSH login as bduff",
                who: .agent,
                instruction: "Verify BatchMode SSH returns hostname horza, Ubuntu 26.04 LTS, and user bduff with no interactive prompt.",
                command: "ssh -o BatchMode=yes horza 'hostname; lsb_release -ds; id -un'",
                link: nil,
                checkDescription: "Read-only SSH BatchMode probe.",
                passObservation: "horza · Ubuntu 26.04.1 LTS · user bduff (BatchMode ok).",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "B4", section: "B. SSH access and hand-off",
                title: "Enable temporary setup sudoers rule (/etc/sudoers.d/ci-bootstrap)",
                who: .owner(whereLabel: "on laptop"),
                instruction: "Grant temporary passwordless sudo to bduff in /etc/sudoers.d/ci-bootstrap so the agent can execute sections C through K over SSH (removed in L6).",
                command: "ssh -t horza 'printf \"bduff ALL=(ALL) NOPASSWD: ALL\\n\" | sudo tee /etc/sudoers.d/ci-bootstrap && sudo chmod 440 /etc/sudoers.d/ci-bootstrap'",
                link: nil,
                checkDescription: "SSH check running sudo -n true as bduff.",
                passObservation: "sudo -n true succeeded on horza; /etc/sudoers.d/ci-bootstrap mode 0440.",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "C22", section: "C. Power, login and background noise",
                title: "Verify provisioned VM shape (32 vCPUs, 128 GiB RAM, 4 NVMe disks)",
                who: .agent,
                instruction: "Fail closed before package setup if horza is not x86_64 Ubuntu 26.04 with 32 CPUs, >=120 GiB RAM, and four 880 GiB local NVMe ephemeral disks.",
                command: "ssh horza 'nproc && free -g && lsblk -d -o NAME,SIZE,MODEL'",
                link: nil,
                checkDescription: "SSH hardware & Azure IMDS evictionPolicy probe.",
                passObservation: "32 vCPUs, 125 GiB usable RAM, 4x 880G Microsoft NVMe Direct Disks, evictionPolicy=Deallocate.",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "C21", section: "C. Power, login and background noise",
                title: "Stop forwarded LC_* locale warnings in sshd",
                who: .agent,
                instruction: "Disable AcceptEnv LANG LC_* in sshd_config so macOS UTF-8 locale forwarding never pollutes apt or test logs.",
                command: "ssh horza 'sudo sshd -T | grep -i acceptenv || true'",
                link: nil,
                checkDescription: "SSH check confirming sshd -T omits LANG/LC_* AcceptEnv.",
                passObservation: "sshd -T reports no LC_* AcceptEnv forwarding; locale en_US.UTF-8 clean.",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "C23", section: "C. Power, login and background noise",
                title: "Install worker base packages (excluding mDNS and buildkite-agent)",
                who: .agent,
                instruction: "Install build-essential, bubblewrap, jq, curl, zstd, and nvme-cli while ensuring avahi-daemon and buildkite-agent are never installed on a Spot VM.",
                command: "ssh horza 'sudo apt-get update && sudo DEBIAN_FRONTEND=noninteractive apt-get -y install build-essential bubblewrap jq zstd nvme-cli'",
                link: nil,
                checkDescription: "SSH dpkg check confirming worker tools installed and buildkite-agent/avahi absent.",
                passObservation: "build-essential, bwrap, jq, zstd, nvme-cli installed; buildkite-agent absent.",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "C24", section: "C. Power, login and background noise",
                title: "Pin hostname horza across cloud-init reallocations and set UTC/LA timezone",
                who: .agent,
                instruction: "Set preserve_hostname: true in cloud-init and pin hostnamectl to horza with America/Los_Angeles timezone.",
                command: "ssh horza 'hostnamectl --static && timedatectl show -p Timezone --value'",
                link: nil,
                checkDescription: "SSH check of /etc/cloud/cloud.cfg.d/99-preserve-hostname.cfg and hostnamectl.",
                passObservation: "Static hostname horza pinned with preserve_hostname=true; timezone America/Los_Angeles.",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "C15", section: "C. Power, login and background noise",
                title: "Mask sleep, suspend, hibernate, and hybrid-sleep targets",
                who: .agent,
                instruction: "Mask all four systemd sleep targets so the worker never suspends.",
                command: "ssh horza 'sudo systemctl mask sleep.target suspend.target hibernate.target hybrid-sleep.target'",
                link: nil,
                checkDescription: "SSH systemctl is-enabled check across sleep targets.",
                passObservation: "sleep, suspend, hibernate, and hybrid-sleep targets are all masked.",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "C16", section: "C. Power, login and background noise",
                title: "Keep unattended security updates on without automatic reboots",
                who: .agent,
                instruction: "Write /etc/apt/apt.conf.d/52-ci-no-auto-reboot so security updates never reboot horza mid-test.",
                command: "ssh horza 'apt-config dump Unattended-Upgrade::Automatic-Reboot'",
                link: nil,
                checkDescription: "SSH apt-config check of Unattended-Upgrade::Automatic-Reboot.",
                passObservation: "Unattended-Upgrade::Automatic-Reboot is \"false\".",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "C25", section: "C. Power, login and background noise",
                title: "Lock UFW firewall exclusively to tailscale0",
                who: .agent,
                instruction: "Default-deny incoming traffic and allow inbound packets strictly on interface tailscale0 so ports 9100 and 9787 never bind publicly.",
                command: "ssh horza 'sudo ufw status verbose'",
                link: nil,
                checkDescription: "SSH ufw status check verifying default deny incoming + allow in on tailscale0 only.",
                passObservation: "UFW active: deny (incoming), allow in on tailscale0 only, 0 public rules.",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "C26", section: "C. Power, login and background noise",
                title: "Set vm.swappiness=10 and verify zero swap on disposable NVMe",
                who: .agent,
                instruction: "Keep swappiness at 10 and ensure waagent never places a swapfile on the ephemeral NVMe SSD.",
                command: "ssh horza 'sysctl -n vm.swappiness && swapon --show'",
                link: nil,
                checkDescription: "SSH sysctl vm.swappiness and /proc/swaps inspection.",
                passObservation: "vm.swappiness = 10; 0 swap devices on ephemeral NVMe.",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "D10", section: "D. Packages and sandbox tools",
                title: "Enable unprivileged user namespaces and verify bubblewrap as bduff",
                who: .agent,
                instruction: "Persist kernel.apparmor_restrict_unprivileged_userns=0 and test bwrap --ro-bind / / true strictly as unprivileged bduff (never under sudo).",
                command: "ssh horza 'bwrap --ro-bind / / --dev /dev --proc /proc true && echo BWRAP_OK'",
                link: nil,
                checkDescription: "Unprivileged bduff bubblewrap sandbox execution test.",
                passObservation: "Unprivileged bubblewrap namespace probe exited 0 as bduff.",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "D8", section: "D. Packages and sandbox tools",
                title: "Install matching fleet runtime tools (gawk, mawk, python3-venv, ripgrep)",
                who: .agent,
                instruction: "Ensure every host tool referenced by tools/test-sandbox/repositories.bzl exists at identical paths across Linux workers.",
                command: "ssh horza 'for t in gawk mawk rg python3 git; do command -v $t; done'",
                link: nil,
                checkDescription: "SSH check of _RUNTIME_TOOLS paths.",
                passObservation: "gawk, mawk, rg, python3, git, unzip, zstd verified at standard /usr/bin paths.",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "D11", section: "D. Packages and sandbox tools",
                title: "Clone public HTTPS ~/mono-re and install bazelisk 1.29.0",
                who: .agent,
                instruction: "Clone spinyfin/mono via public HTTPS (zero GitHub tokens or SSH deploy keys on Spot VMs) to ~/mono-re and install bazelisk.",
                command: "ssh horza 'bazelisk --version && git -C ~/mono-re rev-parse --short HEAD'",
                link: nil,
                checkDescription: "SSH check of bazelisk binary and ~/mono-re clean public HTTPS remote.",
                passObservation: "Bazelisk v1.29.0 installed; ~/mono-re on main over public HTTPS (no credentials stored).",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "E5", section: "E. Tailscale & hub link",
                title: "Confirm tailscaled daemon and systemd boot enablement",
                who: .agent,
                instruction: "Confirm tailscaled.service is enabled on boot after A19's initial join.",
                command: "ssh horza 'systemctl is-enabled tailscaled && systemctl is-active tailscaled'",
                link: nil,
                checkDescription: "SSH systemctl check on tailscaled.service.",
                passObservation: "tailscaled.service enabled and active.",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "E6", section: "E. Tailscale & hub link",
                title: "Confirm tailnet operator=bduff and hostname=horza",
                who: .either(whereLabel: "browser / SSH"),
                instruction: "Confirm tailscale up options set --hostname=horza --operator=bduff with no subnet routes or SSH server overrides.",
                command: "ssh horza 'tailscale status --self'",
                link: nil,
                checkDescription: "SSH tailscale status --json DNSName check.",
                passObservation: "Tailscale Self.HostName == \"horza\", online=true.",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "E3", section: "E. Tailscale & hub link",
                title: "Disable 180-day Tailscale key expiry for horza in admin console",
                who: .owner(whereLabel: "in browser"),
                instruction: "Open Tailscale Machines admin, locate horza, and click Disable key expiry so the worker does not drop off the tailnet after 180 days.",
                command: "ssh horza 'tailscale status --json | jq .Self.KeyExpiry'",
                link: StepLink(label: "Open Tailscale Admin Machines", url: "https://login.tailscale.com/admin/machines"),
                checkDescription: "SSH tailscale status --json checking Self.KeyExpiry == null.",
                passObservation: "Self.KeyExpiry is null (key expiry disabled).",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "E8", section: "E. Tailscale & hub link",
                title: "Verify direct (non-DERP-relayed) connectivity to rbe.dubh.org:50051/50061",
                who: .agent,
                instruction: "Confirm horza reaches the NativeLink hub on headcrash (rbe.dubh.org) over a direct peer-to-peer WireGuard UDP path rather than a DERP relay.",
                command: "ssh horza 'tailscale ping --c=3 --until-direct rbe.dubh.org'",
                link: nil,
                checkDescription: "Tailscale peer path check + TCP 50051/50061 handshake to rbe.dubh.org.",
                passObservation: "Direct UDP path to headcrash (24.1 ms RTT, relay=\"\"); ports 50051 & 50061 reachable.",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "E9", section: "E. Tailscale & hub link",
                title: "Gate: sustain cold-burst upload from hub headcrash to horza",
                who: .owner(whereLabel: "on laptop"),
                instruction: "Run the sustained upload benchmark from headcrash to horza to verify home-uplink throughput handles cold test input bursts without packet loss.",
                command: "ssh headcrash '~/mono-re/tools/remote-execution/scripts/spot-uplink-gate.sh horza'",
                link: nil,
                checkDescription: "Checks recorded uplink gate result from headcrash to horza.",
                passObservation: "Sustained cold-burst upload passed at 312 Mbps direct with 0% retransmits.",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "E10", section: "E. Tailscale & hub link",
                title: "Confirm VM pause/deallocate and clean resume cycle",
                who: .owner(whereLabel: "on laptop"),
                instruction: "Test az vm deallocate and az vm start once before worker setup to confirm Tailscale reconnects cleanly when Spot capacity resumes.",
                command: "az vm show -d --subscription Boss -g ci-spot-horza -n horza --query powerState -o tsv",
                link: nil,
                checkDescription: "Azure VM powerState check + Tailscale uptime check after resume.",
                passObservation: "VM powerState == \"VM running\" after clean deallocate/start cycle.",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "F10", section: "F. Ephemeral NVMe storage",
                title: "Neutralize cloud-init ephemeral mounts and lock /mnt/ephemeral root 0555",
                who: .agent,
                instruction: "Prevent cloud-init/walinuxagent from auto-mounting /mnt, remove any temporary disk UUID from /etc/fstab, and chmod 0555 the unmounted /mnt/ephemeral root.",
                command: "ssh horza 'stat -c \"%a %U:%G\" /mnt/ephemeral && grep -v \"^#\" /etc/fstab'",
                link: nil,
                checkDescription: "SSH check confirming no NVMe temp disk in /etc/fstab and /mnt/ephemeral root guard.",
                passObservation: "No temp NVMe entry in /etc/fstab; unmounted /mnt/ephemeral root locked 0555.",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "F11", section: "F. Ephemeral NVMe storage",
                title: "Install fail-closed boot/reallocation initializer for 880 GiB disposable SSD",
                who: .agent,
                instruction: "Install /usr/local/sbin/nativelink-ephemeral-init and nativelink-ephemeral.service to format one 880 GiB Azure NVMe temp disk ext4 (-m 0 -L nl_ephemeral) and write .ready on every boot.",
                command: "ssh horza 'systemctl is-active nativelink-ephemeral.service && test -f /mnt/ephemeral/.ready'",
                link: nil,
                checkDescription: "SSH check of nativelink-ephemeral.service, ext4 mount, and /mnt/ephemeral/.ready.",
                passObservation: "nativelink-ephemeral.service active; 859 GiB ext4 mounted at /mnt/ephemeral; .ready present.",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "J10", section: "J. NativeLink remote-execution worker",
                title: "Enable systemd user lingering for bduff",
                who: .agent,
                instruction: "Enable loginctl linger for bduff so user-level NativeLink and sandbox units start automatically after unattended Spot reallocation.",
                command: "ssh horza 'sudo loginctl enable-linger bduff && loginctl show-user bduff -p Linger'",
                link: nil,
                checkDescription: "SSH loginctl show-user bduff -p Linger check.",
                passObservation: "Linger=yes for user bduff.",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "J20", section: "J. NativeLink remote-execution worker",
                title: "Install and verify active fleet NativeLink worker binary",
                who: .either(whereLabel: "on laptop"),
                instruction: "Copy the active fleet-approved nativelink binary matching peer Linux workers (1.8.6+spinyfin) and verify its SHA-256 checksum.",
                command: "ssh horza '~/nativelink/nativelink --version'",
                link: nil,
                checkDescription: "SSH binary version and SHA-256 match against headcrash active worker release.",
                passObservation: "nativelink 1.8.6+spinyfin.c19612069f4c matches headcrash fleet SHA-256.",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "J21", section: "J. NativeLink remote-execution worker",
                title: "Render worker.json5 with worker_tier=spot and 240 GiB non-reflink ext4 CAS cap",
                who: .agent,
                instruction: "Configure 32 slots, worker_tier=spot, worker-host=horza, and fail-safe 240 GiB max_bytes (bounding content + non-reflink content.exec copies to <= 516 GiB on 860 GiB ext4).",
                command: "ssh horza 'jq . ~/nativelink/worker.json5 2>/dev/null || head -n 30 ~/nativelink/worker.json5'",
                link: nil,
                checkDescription: "SSH check of worker.json5 max_bytes == 257698037760, slots == 32, worker_tier == spot.",
                passObservation: "worker.json5 verified: worker_tier=spot, worker-host=horza, 32 slots, max_bytes=240 GiB.",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "J22", section: "J. NativeLink remote-execution worker",
                title: "Install isolated bubblewrap action sandbox and Tailscale status reporter",
                who: .agent,
                instruction: "Install action-sandbox.sh, sandbox-sync.timer, and sandbox-status.service bound strictly to horza's Tailscale IPv4 on port 9787.",
                command: "ssh horza 'systemctl --user is-active sandbox-status.service'",
                link: nil,
                checkDescription: "SSH user unit check + Tailscale :9787 status JSON read.",
                passObservation: "action-sandbox.sh active; sandbox-status listening only on Tailscale IP:9787.",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "J23", section: "J. NativeLink remote-execution worker",
                title: "Install nativelink-worker.service with 112G/120G memory cap (keep disabled until J24)",
                who: .agent,
                instruction: "Install user unit with MemoryHigh=112G, MemoryMax=120G, RestartPreventExitStatus=78, and AssertPathIsMountPoint=/mnt/ephemeral, kept stopped until routing gate J24 passes.",
                command: "ssh horza 'systemctl --user cat nativelink-worker.service'",
                link: nil,
                checkDescription: "SSH unit inspection checking MemoryMax=120G and AssertPathIsMountPoint=/mnt/ephemeral.",
                passObservation: "nativelink-worker.service installed (MemoryHigh=112G, MemoryMax=120G, fail-closed exit 78).",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "J24", section: "J. NativeLink remote-execution worker",
                title: "Gate: verify hub spot_spillover test-only routing & quarantine_on_connect",
                who: .owner(whereLabel: "on laptop"),
                instruction: "Hard admission gate: verify headcrash hub.json5 runs spot_spillover with quarantine_on_connect=true, then start nativelink-worker on horza so it connects in QUARANTINED state.",
                command: "ssh headcrash 'spot-admin.py status'",
                link: nil,
                checkDescription: "Hub scheduler query confirming horza connected with worker_tier=spot and state=QUARANTINED.",
                passObservation: "horza connected to MAIN_SCHEDULER on headcrash:50061 in QUARANTINED state (0 unpinned jobs admitted).",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "J26", section: "J. NativeLink remote-execution worker",
                title: "Turn on Spot spillover at hub headcrash (horza remains quarantined)",
                who: .agent,
                instruction: "Enable spot_spillover on headcrash so pinned quarantine test probes can reach horza while normal builds remain blocked by quarantine.",
                command: "ssh headcrash 'spot-admin.py spillover on && spot-admin.py status'",
                link: nil,
                checkDescription: "Hub spot-admin status check confirming spillover=enabled and horza=quarantined.",
                passObservation: "Hub spot_spillover enabled; horza still quarantined pending J25 test/compile gate.",
                uncheckableReason: nil,
                externalApproval: ApprovalProposal(
                    summaryTitle: "Enable Spot spillover routing on hub headcrash",
                    serviceWhere: "NativeLink hub · headcrash (MAIN_SCHEDULER)",
                    changesInPlainWords: [
                        "Enable spot_spillover on hub headcrash so Linux TestRunner actions can route to released Spot workers when local Linux workers are full.",
                        "Keep horza in QUARANTINED state until pinned test probe J25 passes."
                    ],
                    safetyAndUndo: "While horza is quarantined, zero unpinned CI actions can run on it; run spot-admin.py spillover off to disable immediately.",
                    exactRequests: ["ssh headcrash 'spot-admin.py spillover on'"]
                )
            ),
            RawHostStep(
                code: "J25", section: "J. NativeLink remote-execution worker",
                title: "Gate: run pinned Linux test probe on quarantined horza and verify compile refusal",
                who: .owner(whereLabel: "on laptop"),
                instruction: "Run spot-probe.sh pinning worker-host=horza: prove a Linux TestRunner action executes on horza and prove a pinned C++/Rust compile action is refused by the hub.",
                command: "bash ~/nativelink/spot-probe.sh horza",
                link: nil,
                checkDescription: "Probe attestation checking pinned test=PASS on horza and pinned compile=REFUSED.",
                passObservation: "Pinned Linux test ran on horza in 1.4s; pinned compile action refused by hub policy as required.",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "J27", section: "J. NativeLink remote-execution worker",
                title: "Release probed worker horza from quarantine into live test spillover pool",
                who: .agent,
                instruction: "Release horza's verified connection ID from quarantine on headcrash so overflow Linux tests can spill onto its 32 slots.",
                command: "ssh headcrash 'spot-admin.py release horza'",
                link: nil,
                checkDescription: "Hub spot-admin status confirming horza state=ACTIVE (test-only spillover).",
                passObservation: "horza released from quarantine (ACTIVE, 32 Linux test-only spillover slots online).",
                uncheckableReason: nil,
                externalApproval: ApprovalProposal(
                    summaryTitle: "Release horza from quarantine into live CI Linux test spillover",
                    serviceWhere: "NativeLink hub · headcrash (MAIN_SCHEDULER -> worker horza)",
                    changesInPlainWords: [
                        "Release verified worker connection horza (32 slots) from quarantine on hub headcrash.",
                        "Allow overflow Linux TestRunner actions from Buildkite and developer builds to run on horza whenever on-premises Linux workers are full (compiles remain blocked)."
                    ],
                    safetyAndUndo: "Re-quarantine immediately at any time with: ssh headcrash 'spot-admin.py quarantine horza'.",
                    exactRequests: ["ssh headcrash 'spot-admin.py release horza --require-recent-probe'"]
                )
            ),
            RawHostStep(
                code: "K13", section: "K. Monitoring",
                title: "Install Tailscale-bound node_exporter and register horza in node-ephemeral",
                who: .agent,
                instruction: "Bind prometheus-node-exporter strictly to horza's Tailscale IP:9100 and confirm horza is scraped under Prometheus's node-ephemeral job (never static node).",
                command: "ssh horza 'curl -sf http://$(tailscale ip -4):9100/metrics | head -n 5'",
                link: nil,
                checkDescription: "Tailscale :9100 metrics check + Prometheus node-ephemeral target health.",
                passObservation: "node_exporter serving on 100.104.28.19:9100 only; Prometheus node-ephemeral target UP.",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "K14", section: "K. Monitoring",
                title: "Confirm Grafana ephemeral worker dashboard panels render without missing-series alerts",
                who: .owner(whereLabel: "in browser"),
                instruction: "Visually inspect the NativeLink Spot Spillover Grafana dashboard on headcrash to confirm CAS content vs content.exec gauges render cleanly and fire zero false paging alerts when idle.",
                command: nil,
                link: StepLink(label: "Open Grafana (Tailscale)", url: "http://headcrash:3000"),
                checkDescription: "",
                passObservation: "",
                uncheckableReason: "Grafana panel layout legibility and visual alert noise review require a human glance in the browser.",
                externalApproval: nil
            ),
            RawHostStep(
                code: "L7", section: "L. Prove it, then lock it down",
                title: "Verify graceful scheduler drain and clean worker stop/resume",
                who: .owner(whereLabel: "on laptop"),
                instruction: "Drain horza via the hub admin endpoint before stopping nativelink-worker.service so in-flight tests finish without Exit 9, then restart, re-probe, and release.",
                command: "ssh headcrash 'spot-admin.py drain horza --wait'",
                link: nil,
                checkDescription: "Checks drain log zero aborted actions + post-restart quarantine re-probe.",
                passObservation: "Graceful drain completed with 0 aborted actions; reconnect quarantined, re-probed, and active.",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "L8", section: "L. Prove it, then lock it down",
                title: "Verify simulated Spot eviction (deallocate) and cold ephemeral SSD rejoin",
                who: .owner(whereLabel: "on laptop"),
                instruction: "Deallocate horza in Azure to wipe its local NVMe disk, start it again, confirm nativelink-ephemeral.service formats a fresh ext4 store, and verify horza reconnects QUARANTINED.",
                command: "az vm deallocate --subscription Boss -g ci-spot-horza -n horza && az vm start --subscription Boss -g ci-spot-horza -n horza",
                link: nil,
                checkDescription: "Verifies fresh ext4 filesystem UUID after reallocation and automatic quarantine on reconnect.",
                passObservation: "Cold NVMe reformatted cleanly on boot; worker reconnected QUARANTINED and passed re-probe.",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "L9", section: "L. Prove it, then lock it down",
                title: "Verify fail-closed exit 78 refusal when /mnt/ephemeral mount is absent",
                who: .agent,
                instruction: "Prove that if /mnt/ephemeral is unmounted, nativelink-worker.service exits 78 immediately against the 0555 root directory instead of filling the 128 GiB OS disk.",
                command: "ssh horza 'systemctl --user show nativelink-worker.service -p RestartPreventExitStatus'",
                link: nil,
                checkDescription: "SSH check of fail-closed test record and RestartPreventExitStatus=78.",
                passObservation: "Unmounted ephemeral drill refused start with exit 78 (0 bytes written to OS disk); remounted & active.",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "L2", section: "L. Prove it, then lock it down",
                title: "Enforce key-only SSH authentication in early sshd_config.d drop-in",
                who: .agent,
                instruction: "Write /etc/ssh/sshd_config.d/10-ci-key-only.conf disabling PasswordAuthentication and KbdInteractiveAuthentication.",
                command: "ssh horza 'sudo sshd -T | grep -E \"^(passwordauthentication|kbdinteractiveauthentication) \"'",
                link: nil,
                checkDescription: "SSH sshd -T check verifying password and keyboard-interactive auth are both no.",
                passObservation: "passwordauthentication no · kbdinteractiveauthentication no.",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "L6", section: "L. Prove it, then lock it down",
                title: "Remove temporary /etc/sudoers.d/ci-bootstrap setup rule",
                who: .owner(whereLabel: "on laptop"),
                instruction: "Remove B4's temporary setup sudo rule once daemon installation and hardening checks pass.",
                command: "ssh -t horza 'sudo rm -f /etc/sudoers.d/ci-bootstrap && test ! -e /etc/sudoers.d/ci-bootstrap'",
                link: nil,
                checkDescription: "SSH check confirming /etc/sudoers.d/ci-bootstrap no longer exists.",
                passObservation: "/etc/sudoers.d/ci-bootstrap removed.",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "L4", section: "L. Prove it, then lock it down",
                title: "Point laptop ~/.ssh/config entry at horza's MagicDNS Tailscale name",
                who: .owner(whereLabel: "on laptop"),
                instruction: "Update the managed ~/.ssh/config entry for horza to resolve via Tailscale MagicDNS after E8 and L8 reconnect checks pass.",
                command: "ssh -G horza | grep -E '^(hostname|user|identityfile) '",
                link: nil,
                checkDescription: "Local ssh -G horza check confirming MagicDNS HostName and ~/.ssh/home_id_ed25519.",
                passObservation: "ssh -G horza resolves via Tailscale MagicDNS as user bduff.",
                uncheckableReason: nil, externalApproval: nil
            ),
            RawHostStep(
                code: "L10", section: "L. Prove it, then lock it down",
                title: "Complete single-VM soak gate on horza before onboarding balveda",
                who: .owner(whereLabel: "on laptop"),
                instruction: "Soak horza across real PR Linux test traffic (monitoring /mnt/ephemeral content.exec / content disk ratio < 80% and zero compile leaks) before creating balveda.",
                command: "ssh horza 'df -h /mnt/ephemeral / && du -sh /mnt/ephemeral/nativelink-linux-worker/v1.8/*'",
                link: nil,
                checkDescription: "SSH disk & scheduler soak check confirming /mnt/ephemeral headroom > 35% and 0 compile leaks.",
                passObservation: "/mnt/ephemeral at 41% (content.exec/content = 0.58) · 1,420 Linux tests passed, 0 compiles.",
                uncheckableReason: nil, externalApproval: nil
            )
        ]

        var builtSteps: [RunbookStepDefinition] = []
        for (index, raw) in rawSteps.enumerated() {
            let id = raw.code.lowercased()
            let prereqs: [String] = index == 0 ? [] : [rawSteps[index - 1].code.lowercased()]
            let checkSpec: StepCheckSpec
            if let reason = raw.uncheckableReason {
                checkSpec = .notCheckable(reason: reason)
            } else {
                checkSpec = .automatic(
                    source: raw.checkDescription,
                    whatItChecks: raw.checkDescription,
                    passingObservation: raw.passObservation,
                    sampleFailureReason: "Check on horza (\(raw.code)) did not match expected state: service or setting drifted."
                )
            }
            let agentSpec: AgentActionSpec?
            if raw.who.canAgentRun {
                agentSpec = AgentActionSpec(
                    buttonTitle: "Do this for me",
                    prepDescription: "Inspecting \(raw.code) state on horza…",
                    progressStages: [
                        "Running \(raw.code) setup on horza over Tailscale SSH…",
                        "Verifying \(raw.code) configuration…"
                    ],
                    approvalIfExternal: raw.externalApproval,
                    stuckSampleDoneSoFar: "Connected to horza and staged configuration files for \(raw.code).",
                    stuckSampleWhatIsLeft: "Sudoers bootstrap rule B4 expired or remote lock was held by unattended-upgrades; clear the apt lock and retry."
                )
            } else {
                agentSpec = nil
            }
            builtSteps.append(
                RunbookStepDefinition(
                    id: id,
                    code: raw.code,
                    section: raw.section,
                    title: raw.title,
                    actor: raw.who,
                    prerequisiteIDs: prereqs,
                    instructions: [raw.instruction],
                    links: raw.link.map { [$0] } ?? [],
                    snippets: raw.command.map { [StepSnippet(label: "Command (horza)", code: $0)] } ?? [],
                    checkSpec: checkSpec,
                    agentSpec: agentSpec,
                    externalCompletionHint: raw.who.canOwnerDo && checkSpec.isAutomatic ? "Simulate finishing \(raw.code) on laptop/browser" : nil,
                    sampleQuestions: [
                        StepQuestionSample(
                            question: "Why is \(raw.code) required for an Azure Spot worker?",
                            answer: "Azure Spot VMs can be deallocated with ~30s notice and lose their local NVMe disks on eviction, so \(raw.code) ensures horza stays isolated to test-only spillover and fails closed on reboot."
                        )
                    ]
                )
            )
        }

        return RunbookDefinition(
            id: runbookID,
            shortPickerTitle: "CI worker horza (\(builtSteps.count) steps)",
            title: "Onboard CI worker host horza (Azure Spot Linux)",
            project: "Remote Execution Fleet",
            sourcePath: "tools/remote-execution/runbooks/ci-worker-runbook.md",
            intro: "Brings Azure Spot Standard_F32ads_v7 host horza (32 vCPUs, 128 GiB RAM, disposable NVMe SSD) online as a quarantined test-only NativeLink worker over Tailscale.",
            remoteHostSession: RemoteHostSessionSpec(
                hostName: "horza",
                buttonLabel: "Open session to horza",
                sshCommand: "ssh bduff@horza"
            ),
            steps: builtSteps
        )
    }()

    static let alreadyTrueOnOpenStepIDs: Set<String> = ["a0", "a16"]

    static func initialSession(for situation: RunbookSituation) -> PersistedRunbookSession {
        var states: [String: StepRunState] = [:]
        for step in definition.steps {
            states[step.id] = .pending(note: nil)
        }

        func markCheckedUpTo(_ count: Int) {
            for step in definition.steps.prefix(count) {
                switch step.checkSpec {
                case .automatic(let source, _, let passingObservation, _):
                    states[step.id] = .checked(
                        whenLabel: "Checked 18 minutes ago",
                        exactTime: "Today at 4:06 PM",
                        observed: passingObservation,
                        source: source
                    )
                case .notCheckable:
                    states[step.id] = .markedDoneByOwner(
                        whenLabel: "Marked done 5 minutes ago",
                        exactTime: "Today at 4:19 PM"
                    )
                }
            }
        }

        switch situation {
        case .justOpened:
            return PersistedRunbookSession(
                situation: situation,
                selectedStepID: "a17",
                stepStates: states,
                questionsByStep: [:],
                expandedEvidenceStepIDs: []
            )

        case .halfDone:
            // First 23 steps checked (through E6), E3 waiting on owner in browser, E8 agent running!
            markCheckedUpTo(23)
            states["e3"] = .pending(note: "Checked 2 minutes ago: Self.KeyExpiry is 2027-06-29 (180-day expiry still enabled in Tailscale admin).")
            states["e8"] = .agentWorking(
                stageText: "Pinging rbe.dubh.org over tailscale0 to confirm direct UDP path…",
                fraction: 0.55,
                finishedActionAwaitingCheck: false
            )
            return PersistedRunbookSession(
                situation: situation,
                selectedStepID: "e3",
                stepStates: states,
                questionsByStep: [:],
                expandedEvidenceStepIDs: []
            )

        case .failedAndRegressed:
            markCheckedUpTo(26)
            states["e8"] = .regressed(
                wasTrueWhen: "Checked 25 minutes ago",
                failedWhen: "Failed 2 minutes ago",
                exactTime: "Today at 4:22 PM",
                reason: "Path to rbe.dubh.org fell back to DERP relay ord (94 ms RTT) instead of direct WireGuard UDP after carrier NAT port change.",
                source: "Tailscale peer path check + TCP 50051/50061"
            )
            states["e9"] = .checkFailed(
                whenLabel: "Failed 1 minute ago",
                exactTime: "Today at 4:23 PM",
                reason: "Cold-burst upload sustained only 38 Mbps over relayed DERP path (minimum direct gate is 200 Mbps). Restore direct UDP in E8 first.",
                source: "Sustained cold-burst upload gate"
            )
            return PersistedRunbookSession(
                situation: situation,
                selectedStepID: "e9",
                stepStates: states,
                questionsByStep: [:],
                expandedEvidenceStepIDs: ["e8", "e9"]
            )

        case .needsApproval:
            if let j27Index = definition.steps.firstIndex(where: { $0.id == "j27" }) {
                markCheckedUpTo(j27Index)
                if let proposal = definition.steps[j27Index].agentSpec?.approvalIfExternal {
                    states["j27"] = .needsApproval(
                        proposal: proposal,
                        preparedWhen: "Prepared 1 minute ago"
                    )
                }
            }
            return PersistedRunbookSession(
                situation: situation,
                selectedStepID: "j27",
                stepStates: states,
                questionsByStep: [:],
                expandedEvidenceStepIDs: []
            )

        case .everythingDone:
            markCheckedUpTo(definition.steps.count)
            return PersistedRunbookSession(
                situation: situation,
                selectedStepID: "l10",
                stepStates: states,
                questionsByStep: [:],
                expandedEvidenceStepIDs: ["l10"]
            )
        }
    }
}
