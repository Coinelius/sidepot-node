use std::{
    collections::HashSet,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    ops::Deref,
    path::PathBuf,
    sync::LazyLock,
};

use clap::{Arg, Parser};
use thunder::types::{Network, THIS_SIDECHAIN};

use crate::util::saturating_pred_level;

#[derive(Clone, Debug)]
pub struct Config {
    pub add_peers: HashSet<thunder::types::net::PeerAddress>,
    pub datadir: PathBuf,
    pub headless: bool,
    /// If None, logging to file should be disabled.
    pub log_dir: Option<PathBuf>,
    pub log_level: tracing::Level,
    pub log_level_file: tracing::Level, // Level for logs that get written to file
    pub mainchain_grpc_url: url::Url,
    pub mnemonic_seed_phrase_path: Option<PathBuf>,
    pub net_addr: SocketAddr,
    pub network: Network,
    pub network_magic_override: Option<thunder::net::peer_message::MagicBytes>,
    pub private_rpc_addr: SocketAddr,
    pub rpc_addr: SocketAddr,
    pub server_names: HashSet<String>,
    pub wallet_dir: PathBuf,
}

impl Config {
    /// Log all fields at info level
    #[track_caller]
    pub fn log_all_fields(&self, msg: &str) {
        let Self {
            add_peers,
            datadir,
            headless,
            log_dir,
            log_level,
            log_level_file,
            mainchain_grpc_url,
            mnemonic_seed_phrase_path,
            net_addr,
            network,
            network_magic_override,
            private_rpc_addr,
            rpc_addr,
            server_names,
            wallet_dir,
        } = self;
        let add_peers = std::fmt::from_fn(|f| {
            f.debug_set()
                .entries(add_peers.iter().map(|peer_addr| {
                    std::fmt::from_fn(|f| std::fmt::Display::fmt(peer_addr, f))
                }))
                .finish()
        });
        tracing::info!(
            %add_peers,
            datadir = %datadir.display(),
            %headless,
            log_dir = log_dir.as_ref().map(|path|
                tracing::field::display(path.display())
            ),
            %log_level,
            %log_level_file,
            %mainchain_grpc_url,
            mnemonic_seed_phrase_path = mnemonic_seed_phrase_path.as_ref()
                .map(|path| tracing::field::display(path.display())),
            %net_addr,
            %network,
            network_magic_override = network_magic_override.map(|magic|
                tracing::field::display(const_hex::encode(magic))
            ),
            %private_rpc_addr,
            %rpc_addr,
            ?server_names,
            wallet_dir = %wallet_dir.display(),
            msg,
        )
    }
}

const fn ipv4_socket_addr(ipv4_octets: [u8; 4], port: u16) -> SocketAddr {
    let [a, b, c, d] = ipv4_octets;
    let ipv4 = Ipv4Addr::new(a, b, c, d);
    SocketAddr::new(IpAddr::V4(ipv4), port)
}

static DEFAULT_DATA_DIR: LazyLock<Option<PathBuf>> =
    LazyLock::new(|| match dirs::data_dir() {
        None => {
            tracing::warn!("Failed to resolve default data dir");
            None
        }
        Some(data_dir) => Some(data_dir.join("sidepot")),
    });

/// Sidepot's own version, beside the Thunder version it is built on.
const SIDEPOT_VERSION: &str =
    concat!("0.2.4-rc1 (on Thunder ", env!("CARGO_PKG_VERSION"), ")");

/// Sidepot: the eCash mainnet height at which the 0.2.0 rules begin (coin deposits, and the key price step by
/// blocks left). Every mainnet node must agree on it.
const MAINNET_FORK_HEIGHT: u32 = 985_824;

const DEFAULT_NET_ADDR: SocketAddr =
    ipv4_socket_addr([0, 0, 0, 0], 4000 + THIS_SIDECHAIN as u16);

const DEFAULT_RPC_ADDR: SocketAddr =
    ipv4_socket_addr([127, 0, 0, 1], 6000 + THIS_SIDECHAIN as u16);

/// Implement arg manually so that there is only a default if we can resolve
/// the default data dir
#[derive(Clone, Debug)]
#[repr(transparent)]
struct DatadirArg(PathBuf);

impl clap::FromArgMatches for DatadirArg {
    fn from_arg_matches(
        matches: &clap::ArgMatches,
    ) -> Result<Self, clap::Error> {
        let mut matches = matches.clone();
        Self::from_arg_matches_mut(&mut matches)
    }

    fn from_arg_matches_mut(
        matches: &mut clap::ArgMatches,
    ) -> Result<Self, clap::Error> {
        let datadir = matches
            .remove_one::<PathBuf>("DATADIR")
            .expect("`datadir` is required");
        Ok(Self(datadir))
    }

    fn update_from_arg_matches(
        &mut self,
        matches: &clap::ArgMatches,
    ) -> Result<(), clap::Error> {
        let mut matches = matches.clone();
        self.update_from_arg_matches_mut(&mut matches)
    }

    fn update_from_arg_matches_mut(
        &mut self,
        matches: &mut clap::ArgMatches,
    ) -> Result<(), clap::Error> {
        if let Some(datadir) = matches.remove_one("DATADIR") {
            self.0 = datadir;
        }
        Ok(())
    }
}

impl clap::Args for DatadirArg {
    fn augment_args(cmd: clap::Command) -> clap::Command {
        cmd.arg({
            let arg = Arg::new("DATADIR")
                .value_parser(clap::builder::PathBufValueParser::new())
                .long("datadir")
                .short('d')
                .help("Data directory for storing blockchain and wallet data");
            match DEFAULT_DATA_DIR.deref() {
                None => arg.required(true),
                Some(datadir) => {
                    arg.required(false).default_value(datadir.as_os_str())
                }
            }
        })
    }

    fn augment_args_for_update(cmd: clap::Command) -> clap::Command {
        Self::augment_args(cmd)
    }
}

#[inline(always)]
fn parse_network_magic(s: &str) -> Result<[u8; 4], const_hex::FromHexError> {
    const_hex::decode_to_array(s)
}

#[derive(Clone, Debug, Parser)]
#[command(name = "sidepot-node", author, version = SIDEPOT_VERSION, about, long_about = None)]
pub(super) struct Cli {
    /// Additional peers to dial on startup, as `host:port`. May be given
    /// more than once, and is dialed in addition to the network's built-in
    /// seed peers.
    #[arg(long = "add-peer")]
    add_peers: Vec<thunder::types::net::PeerAddress>,
    /// Data directory for storing blockchain data.
    /// Wallet data is stored here by default.
    #[command(flatten)]
    datadir: DatadirArg,
    /// If specified, the gui will not launch.
    #[arg(long)]
    headless: bool,
    /// Directory in which to store log files.
    /// Defaults to `<DATADIR>/logs/v<VERSION>`, where `<DATADIR>` is thunder's data
    /// directory, and `<VERSION>` is the thunder app version.
    /// By default, only logs at the WARN level and above are logged to file.
    /// If set to the empty string, logging to file will be disabled.
    #[arg(long)]
    log_dir: Option<PathBuf>,

    /// Log level for logs that get written to file
    #[arg(default_value_t = tracing::Level::WARN, long)]
    log_level_file: tracing::Level,

    /// Log level
    #[arg(default_value_t = tracing::Level::DEBUG, long)]
    log_level: tracing::Level,

    /// Connect to mainchain node gRPC server running at this URL
    #[arg(default_value = "http://localhost:50051", long)]
    mainchain_grpc_url: url::Url,

    /// Path to a mnemonic seed phrase
    #[arg(long)]
    mnemonic_seed_phrase_path: Option<PathBuf>,
    /// Socket address to use for P2P networking
    #[arg(default_value_t = DEFAULT_NET_ADDR, long, short)]
    net_addr: SocketAddr,
    /// Sidepot: a public address (IP:port) other nodes reach this node at, which it then never dials. For a
    /// node behind one of the built-in seed addresses. May be given more than once.
    #[arg(long)]
    own_addr: Vec<SocketAddr>,
    /// Set the network. Setting this may affect other defaults.
    #[arg(default_value_t, long, value_enum)]
    network: Network,
    /// Manually provide the network magic bytes
    #[arg(long, value_parser = parse_network_magic)]
    network_magic: Option<[u8; 4]>,
    /// Socket address to host the private RPC server
    /// [default: the RPC server's address]
    #[arg(long, short)]
    private_rpc_addr: Option<SocketAddr>,
    /// Socket address to host the RPC server
    #[arg(default_value_t = DEFAULT_RPC_ADDR, long, short)]
    rpc_addr: SocketAddr,
    /// Host name used by the p2p server.
    /// This option can be specified multiple times.
    #[arg(long = "server-name")]
    server_names: Vec<String>,
    /// Data directory for storing wallet data
    #[arg(long)]
    wallet_dir: Option<PathBuf>,
    /// Sidepot: the first L1 block of the game.
    #[arg(default_value_t = 984_960, long)]
    game_start_height: u32,
    /// Sidepot: hash of the L1 block that mined the slot proposal, as the L1 node prints it. Entries are signed
    /// for it. The default is eCash mainnet block 982,723.
    #[arg(
        default_value = "0000000000000000019340956c9c00140207ee2ad5c683894a51bbe072bbbf33",
        long
    )]
    game_anchor: bitcoin::BlockHash,
    /// Sidepot: JSON-RPC URL of the L1 node the enforcer runs against. The game reads every L1 block from it,
    /// so it must keep block undo data (not pruned).
    #[arg(default_value = "http://127.0.0.1:8332", long)]
    l1_rpc_url: String,
    /// Sidepot: base URL of an Esplora server to read L1 blocks from instead of the L1 node, for a node with a
    /// remote enforcer and no L1 node beside it. Blocks are checked against their hash; the fee of a block's
    /// BMM request is taken on the server's word.
    #[arg(long)]
    l1_esplora_url: Option<String>,
    /// Sidepot: the L1 node's cookie file.
    #[arg(long)]
    l1_rpc_cookie: Option<PathBuf>,
    /// Sidepot: `user:password` for the L1 node's RPC, if it has no cookie file.
    #[arg(long)]
    l1_rpc_userpass: Option<String>,
    /// Sidepot: the account key (64 hex characters, BIP340 x-only) that receives the block bonuses of blocks
    /// this node produces. Without it, bonuses go to an account nobody can cash out.
    #[arg(long, value_parser = parse_account_key)]
    producer_key: Option<[u8; 32]>,
    /// Sidepot: the pending fork's activation height on L1. One height turns on every pending rule. Coin
    /// deposits: a Sidepot block may hold game deposit outputs (an ordinary coin moved into a game account by
    /// a sidechain transaction) only if the L1 block its BMM request names is at this height or above. The
    /// price step by blocks left: an L1 block at this height or above with a buy steps the key price by the
    /// blocks left on the round's clock (1% rising to 3%, then 10% in the final 6) instead of a flat 1%.
    /// Consensus rules: every node of a network must use the same value. On mainnet the default is eCash
    /// block 985,824; on other networks there is none, and without this flag neither rule is ever active.
    #[arg(long)]
    game_fork_height: Option<u32>,
    /// Sidepot, test networks only: a different activation height for coin deposits alone, for a test chain
    /// that held coin deposits before the rest of the fork existed. With `--game-fork-height` it replaces
    /// that height for coin deposits; without, it turns on coin deposits only. Refused on mainnet, where the
    /// fork has one height.
    #[arg(long)]
    game_coin_deposits_height: Option<u32>,
}

fn parse_account_key(s: &str) -> Result<[u8; 32], String> {
    let bytes = const_hex::decode(s).map_err(|err| err.to_string())?;
    bytes
        .try_into()
        .map_err(|_| "an account key is 32 bytes".to_owned())
}

impl Cli {
    pub fn get_config(self) -> anyhow::Result<Config> {
        let datadir = self.datadir.0;
        let log_dir = match self.log_dir {
            None => {
                let version_dir_name =
                    format!("v{}", env!("CARGO_PKG_VERSION"));
                let log_dir = datadir.join("logs").join(version_dir_name);
                Some(log_dir)
            }
            Some(log_dir) => {
                if log_dir.as_os_str().is_empty() {
                    None
                } else {
                    Some(log_dir)
                }
            }
        };
        let log_level = if self.headless {
            self.log_level
        } else {
            saturating_pred_level(self.log_level)
        };
        let wallet_dir = self.wallet_dir.unwrap_or_else(|| datadir.clone());
        if self.game_coin_deposits_height.is_some()
            && self.network == Network::Mainnet
        {
            anyhow::bail!(
                "--game-coin-deposits-height is for test networks; on mainnet the fork has one height, \
                 --game-fork-height"
            );
        }
        let game_config = thunder::game::Config {
            start_height: self.game_start_height,
            anchor: {
                use bitcoin::hashes::Hash as _;
                self.game_anchor.to_byte_array()
            },
            l1_rpc_url: self.l1_rpc_url,
            l1_esplora_url: self.l1_esplora_url,
            l1_rpc_cookie: self.l1_rpc_cookie,
            l1_rpc_userpass: self.l1_rpc_userpass,
            producer: self.producer_key.unwrap_or([0; 32]),
            fork_height: self.game_fork_height.or(
                (self.network == Network::Mainnet)
                    .then_some(MAINNET_FORK_HEIGHT),
            ),
            coin_deposits_height_override: self.game_coin_deposits_height,
        };
        thunder::net::set_own_addrs(self.own_addr.iter().copied());
        if thunder::game::set_config(game_config).is_err() {
            anyhow::bail!("the game config was already set");
        }
        Ok(Config {
            add_peers: HashSet::from_iter(self.add_peers),
            datadir,
            headless: self.headless,
            log_dir,
            log_level,
            log_level_file: self.log_level_file,
            mainchain_grpc_url: self.mainchain_grpc_url,
            mnemonic_seed_phrase_path: self.mnemonic_seed_phrase_path,
            net_addr: self.net_addr,
            network: self.network,
            network_magic_override: self.network_magic,
            private_rpc_addr: self.private_rpc_addr.unwrap_or(self.rpc_addr),
            rpc_addr: self.rpc_addr,
            server_names: HashSet::from_iter(self.server_names),
            wallet_dir,
        })
    }
}
