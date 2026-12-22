// THE CAPABILITY NAMES THE BROKER RESOLVES for the services this crate added to the system: one name per
// root, because the root is the authority. They live here and not in `rt` beside the older names because
// `rt` is the runtime every staged library links, and a change to its sources is a new `lsrt` identity -
// which the foreign quarantine artifacts, linked against the runtime as it was and not rebuilt by this tree,
// would then refuse. Every user of these names is in this crate.

// BLUETOOTHSERVICE'S THREE AUTHORITIES, one name per root, because the root is the authority: a
// component granted the read name cannot resolve the operator one. The profile name is InputService's
// role tag, which is what that service re-resolves after the stack is restarted.
pub const CAP_BT_READ: &[u8] = b"BTREAD";
pub const CAP_BT_OPERATOR: &[u8] = b"BTOPERATOR";
pub const CAP_BT_PROFILE: &[u8] = b"BLUETOOTH";
// BluetoothService's minting root: applications' GATT grants, minted by PermissionManager.
pub const CAP_BT_ADMIN: &[u8] = b"BTADMIN";
// BLUETOOTHSERVICE'S AUDIO ROOT: the endpoints AudioService alone resolves and opens - re-resolved, as InputService
// re-resolves the profile one, when the stack has been restarted.
pub const CAP_BT_AUDIO: &[u8] = b"BTAUDIO";
// BLUETOOTHSERVICE'S NETWORK ROOT: the PAN links NetworkService alone resolves and opens, re-resolved in the same way.
pub const CAP_BT_NETWORK: &[u8] = b"BTNETWORK";
// AUDIOSERVICE'S OPERATOR ROOT: the inventory, the defaults and the levels, which PermissionManager resolves for
// `audioctl`'s grant.
pub const CAP_AUDIO_CONTROL: &[u8] = b"AUDIOCONTROL";
// POWERSERVICE'S TWO ROOTS: normalised state, and the device controls an operator may use. Resolved
// by name like the Bluetooth ones, so PermissionManager holds neither from bring-up and its grants
// survive a restart of the service.
pub const CAP_POWER_STATE: &[u8] = b"POWERSTATE";
pub const CAP_POWER_CONTROL: &[u8] = b"POWERCONTROL";
// SMARTCARDSERVICE'S MINTING ROOT, which PermissionManager alone resolves: every smart-card grant is a
// connection minted from it for one reader and one component.
pub const CAP_SMARTCARD_ADMIN: &[u8] = b"SMARTCARDADMIN";
// MODEMSERVICE'S OBSERVATION ROOT, which a `modem-state` grant is a connection from, and its minting root,
// which PermissionManager alone resolves for the three minted authorities.
pub const CAP_MODEM_STATE: &[u8] = b"MODEMSTATE";
pub const CAP_MODEM_ADMIN: &[u8] = b"MODEMADMIN";
// TPMSERVICE'S MINTING ROOT, which PermissionManager alone resolves: every TPM grant - observation, measurement
// or sealing - is a connection minted from it for one component and one task.
pub const CAP_TPM_ADMIN: &[u8] = b"TPMADMIN";
pub const CAP_CAMERA: &[u8] = b"CAMERA";
pub const CAP_CAMERA_ADMIN: &[u8] = b"CAMERAADMIN";
pub const CAP_MIDI: &[u8] = b"MIDI";
pub const CAP_MIDI_ADMIN: &[u8] = b"MIDIADMIN";
// SPOOLSERVICE'S ONE ROOT: every `spool` grant is a fresh connection from it, and that connection is the
// grant context its jobs are charged to.
pub const CAP_SPOOL: &[u8] = b"SPOOL";
// MEDIAIMPORTSERVICE'S ONE ROOT: every `media-import` grant is a fresh, read-only connection from it.
pub const CAP_MEDIA_IMPORT: &[u8] = b"IMPORT";
// ADMINSERVICE'S THREE ROOTS: the request factory PermissionManager alone resolves and mints every
// `admin-request` connection from, the operator's journal view an `admin-audit` grant is a connection from, and
// the development image's test controls.
pub const CAP_ADMIN_FACTORY: &[u8] = b"ADMINFACTORY";
pub const CAP_ADMIN_AUDIT: &[u8] = b"ADMINAUDIT";
pub const CAP_ADMIN_TEST: &[u8] = b"ADMINTEST";
// THE BMC SERVICE'S ONE ROOT: every `bmc` grant is a fresh connection from it.
pub const CAP_BMC: &[u8] = b"BMC";
// TYPECSERVICE'S TWO ROOTS: the read, and the operator's requests.
pub const CAP_TYPEC: &[u8] = b"TYPEC";
pub const CAP_TYPEC_CONTROL: &[u8] = b"TYPECCONTROL";
// SERVICEMANAGER'S SLEEP AUTHORITY: every `system-sleep` grant is a fresh connection it mints itself - it serves the
// interface, so no service's root stands behind the name.
pub const CAP_SLEEP: &[u8] = b"SLEEP";
// AND ITS SCHEDULED WAKE, a grant of its own: a `system-sleep` connection minted with it may schedule a wake.
pub const CAP_SLEEP_WAKE: &[u8] = b"SLEEPWAKE";
// PROCESSORPOWERSERVICE'S OPERATOR ROOT: every `processor-power` grant is a fresh connection from it.
pub const CAP_PROCESSOR_POWER: &[u8] = b"PROCESSORPOWER";
// THE BRIGHTNESS: read from DisplayService's `BRIGHTNESS` root, set through the brightness policy's `CONTROL` root.
pub const CAP_BRIGHTNESS: &[u8] = b"BRIGHTNESS";
pub const CAP_BRIGHTNESS_CONTROL: &[u8] = b"BRIGHTNESSCONTROL";
// AND THE RESTART SETTINGS: ServiceManager's `restart-policy`, which changes what is stored for the services and the
// drivers. Resolved by PermissionManager for each launch of `restartctl`, and served by the supervisor itself.
pub const CAP_RESTART_POLICY: &[u8] = b"RESTARTPOLICY";
