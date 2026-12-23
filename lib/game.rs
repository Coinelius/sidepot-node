//! Sidepot: what the game needs from L1 beyond what the enforcer reports.
//!
//! The enforcer gives a sidechain its deposits, withdrawal events and BMM commitments. The game also reads every
//! L1 block's entries (signed instructions in `OP_RETURN` outputs of ordinary transactions), whether the block
//! holds any transaction besides its coinbase (only such blocks tick the game clock), and the fee of the accepted
//! BMM request (the bid that sizes the block bonus). Those come from the L1 node's own RPC, the node the enforcer
//! already runs against.

use std::{path::PathBuf, sync::OnceLock, time::Duration};

use base64::Engine as _;
use bitcoin::hashes::Hash as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sidepot_core::{Bmm, Domain, Entry, Fork, Game, Params};
use sneed::RoTxn;

use crate::{
    archive::{self, Archive},
    state::{self, State},
    types::{
        Address, BlockHash, GetValue as _, Output, OutputContent,
        THIS_SIDECHAIN, proto::mainchain::BlockEvent,
    },
};

/// How this node reads the game. Set once at startup; without it the game is off, as in unit tests of the
/// unmodified sidechain logic.
#[derive(Clone, Debug)]
pub struct Config {
    /// The first L1 block of the game: block 1 of round 1, if it holds a transaction.
    pub start_height: u32,
    /// Hash of the L1 block that mined the slot proposal, in header byte order. Entries are signed for it.
    pub anchor: [u8; 32],
    /// JSON-RPC URL of the L1 node.
    pub l1_rpc_url: String,
    /// Base URL of an Esplora server to read L1 blocks from instead of the L1 node.
    pub l1_esplora_url: Option<String>,
    /// The L1 node's cookie file, read on every request since it changes when the node restarts.
    pub l1_rpc_cookie: Option<PathBuf>,
    /// `user:password`, used when there is no cookie file.
    pub l1_rpc_userpass: Option<String>,
    /// The account key (BIP340 x-only) this node names in the blocks it produces, to receive block bonuses.
    pub producer: [u8; 32],
    /// The pending fork's activation height on L1: one height that turns on every pending rule. `None`: no
    /// fork, the rules every network has had so far. The rules key on it in two ways:
    /// - coin deposits: a Sidepot block may hold game deposit outputs (an ordinary coin moved into a game
    ///   account by a sidechain transaction) only if the L1 block its BMM request names is at this height or
    ///   above (see [`Config::coin_deposits_height`]);
    /// - the price step by blocks left: applies to each L1 block the game processes whose own height is this
    ///   or above (see [`Config::fork`]). A Sidepot block processes L1 blocks up to two below the one that
    ///   accepts it, so the first block with coin deposits comes before the first L1 block priced the new way
    ///   is processed.
    pub fork_height: Option<u32>,
    /// For test networks only: a different activation height for coin deposits than `fork_height`, for a chain
    /// that already holds coin deposits from before the rest of the fork was written. The command line
    /// refuses it on mainnet.
    pub coin_deposits_height_override: Option<u32>,
}

static CONFIG: OnceLock<Config> = OnceLock::new();

/// Returns the config back if one was already set.
pub fn set_config(config: Config) -> Result<(), Box<Config>> {
    CONFIG.set(config).map_err(Box::new)
}

pub fn config() -> Option<&'static Config> {
    CONFIG.get()
}

impl Config {
    pub fn domain(&self) -> Domain {
        Domain {
            anchor: self.anchor,
            slot: THIS_SIDECHAIN,
        }
    }

    /// The activation height of coin deposits: the fork's, unless a test network overrides it.
    pub fn coin_deposits_height(&self) -> Option<u32> {
        self.coin_deposits_height_override.or(self.fork_height)
    }

    /// The fork as the rules crate takes it, for every L1 block the game processes. It is not part of the game
    /// state (the header commits to that, so it must serialize as it always has): [`run`], the one place this
    /// node processes L1 blocks, hands it over with each block.
    pub fn fork(&self) -> Fork {
        Fork::at(self.fork_height)
    }
}

/// The fork this node runs the game with: [`Fork::OFF`] while the game is off or has no fork height.
pub fn fork() -> Fork {
    config().map_or(Fork::OFF, Config::fork)
}

/// The game before any L1 block has been processed, if the game is on.
pub fn initial() -> Option<Game> {
    config().map(|config| {
        Game::new(Params::default(), config.domain(), config.start_height)
    })
}

/// What the game reads from one L1 block.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct MainGameData {
    /// Transactions in the block, coinbase included. A block with only its coinbase does not tick the clock.
    pub n_tx: u32,
    /// Every well-formed entry in the block's non-coinbase transactions, encoded, in block order.
    pub entries: Vec<Vec<u8>>,
    /// Fee, in sats, of the BMM request (M8) this block accepted for this slot, if it accepted one.
    pub bmm_bid: Option<u64>,
}

impl MainGameData {
    pub fn is_empty_block(&self) -> bool {
        self.n_tx <= 1
    }

    pub fn decode_entries(&self) -> Vec<Entry> {
        self.entries
            .iter()
            .filter_map(|bytes| Entry::decode(bytes).ok())
            .collect()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    #[error("the game is not configured")]
    NoConfig,
    #[error("cannot read the L1 node's cookie file {path}: {source}")]
    Cookie {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("L1 node RPC `{method}` failed: {message}")]
    Rpc {
        method: &'static str,
        message: String,
    },
    #[error("Esplora request `{path}` failed: {message}")]
    Esplora { path: String, message: String },
    #[error("L1 source returned a malformed block {block_hash}: {what}")]
    Malformed {
        block_hash: bitcoin::BlockHash,
        what: &'static str,
    },
}

fn rpc(
    config: &Config,
    method: &'static str,
    params: Value,
) -> Result<Value, FetchError> {
    let auth = match (&config.l1_rpc_cookie, &config.l1_rpc_userpass) {
        (Some(path), _) => std::fs::read_to_string(path).map_err(|source| {
            FetchError::Cookie {
                path: path.clone(),
                source,
            }
        })?,
        (None, Some(userpass)) => userpass.clone(),
        (None, None) => String::new(),
    };
    let auth = base64::engine::general_purpose::STANDARD.encode(auth.trim());
    let err = |message: String| FetchError::Rpc { method, message };
    let reply: Value = ureq::post(&config.l1_rpc_url)
        .timeout(Duration::from_secs(120))
        .set("Authorization", &format!("Basic {auth}"))
        .send_json(
            json!({"jsonrpc": "2.0", "id": 0, "method": method, "params": params}),
        )
        .map_err(|e| err(e.to_string()))?
        .into_json()
        .map_err(|e| err(e.to_string()))?;
    match &reply["error"] {
        Value::Null => Ok(reply["result"].clone()),
        e => Err(err(e.to_string())),
    }
}

fn script(output: &Value) -> Option<Vec<u8>> {
    const_hex::decode(output["scriptPubKey"]["hex"].as_str()?).ok()
}

fn sats(value: &Value) -> Option<u64> {
    Some((value.as_f64()? * 1e8).round() as u64)
}

/// Index of the block's BMM request for this slot: the M8 transaction that commits to the h* the coinbase's M7
/// accepts and to the previous block (an M8 is only valid in the block after the one it names). `txs` are the
/// output scripts of each transaction, coinbase first; `prev` is the previous block's hash in header byte order.
fn bmm_request(txs: &[Vec<Vec<u8>>], prev: &[u8; 32]) -> Option<usize> {
    let hstar = txs.first()?.iter().find_map(|script| match script.as_slice() {
        [0x6a, 0x25, 0xd1, 0x61, 0x73, 0x68, slot, h @ ..]
            if *slot == THIS_SIDECHAIN && h.len() == 32 =>
        {
            Some(h.to_vec())
        }
        _ => None,
    })?;
    txs.iter().enumerate().skip(1).find_map(|(index, scripts)| {
        scripts
            .iter()
            .any(|script| match script.as_slice() {
                [0x6a, 0x44, 0x00, 0xbf, 0x00, slot, rest @ ..] => {
                    *slot == THIS_SIDECHAIN
                        && rest.len() == 64
                        && rest[..32] == hstar[..]
                        && rest[32..] == prev[..]
                }
                _ => false,
            })
            .then_some(index)
    })
}

/// What the game reads from a block, given every transaction's output scripts (coinbase first), the previous
/// block's hash in header byte order, and a way to learn one transaction's fee.
fn game_data(
    txs: &[Vec<Vec<u8>>],
    prev: &[u8; 32],
    fee_of: impl FnOnce(usize) -> Result<Option<u64>, FetchError>,
) -> Result<MainGameData, FetchError> {
    let entries = txs
        .iter()
        .skip(1)
        .flatten()
        .filter_map(|script| Entry::from_script(script)?.ok())
        .map(|entry| entry.encode())
        .collect();
    let bmm_bid = match bmm_request(txs, prev) {
        Some(index) => fee_of(index)?,
        None => None,
    };
    Ok(MainGameData {
        n_tx: txs.len() as u32,
        entries,
        bmm_bid,
    })
}

/// Reads one L1 block: from the Esplora server if one is configured, otherwise from the L1 node.
pub fn fetch(
    block_hash: &bitcoin::BlockHash,
) -> Result<MainGameData, FetchError> {
    let config = config().ok_or(FetchError::NoConfig)?;
    match &config.l1_esplora_url {
        Some(esplora) => retry_esplora(ESPLORA_RETRY_DELAYS, || {
            fetch_esplora(esplora, block_hash)
        }),
        None => fetch_rpc(config, block_hash),
    }
}

/// How many L1 blocks to read at the same time: several from an Esplora server, where each read is mostly
/// waiting on the network, and one from an L1 node.
pub fn fetch_concurrency() -> usize {
    match config() {
        Some(config) if config.l1_esplora_url.is_some() => 6,
        _ => 1,
    }
}

/// How long to wait before each new try of a failed Esplora read.
const ESPLORA_RETRY_DELAYS: &[Duration] = &[
    Duration::from_secs(1),
    Duration::from_secs(3),
    Duration::from_secs(9),
];

/// Tries `read` again when a request to the Esplora server failed. A block that fails its checks is not asked
/// for again.
fn retry_esplora<T>(
    delays: &[Duration],
    read: impl Fn() -> Result<T, FetchError>,
) -> Result<T, FetchError> {
    for delay in delays {
        match read() {
            Err(err @ FetchError::Esplora { .. }) => {
                tracing::debug!("{err}; trying again in {delay:?}");
                std::thread::sleep(*delay);
            }
            result => return result,
        }
    }
    read()
}

/// Keeps connections to the Esplora server open between reads.
fn esplora_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .max_idle_connections_per_host(6)
            .build()
    })
}

/// Reads one L1 block from the L1 node. Needs the block's undo data (an unpruned node), for transaction fees.
fn fetch_rpc(
    config: &Config,
    block_hash: &bitcoin::BlockHash,
) -> Result<MainGameData, FetchError> {
    let malformed = |what| FetchError::Malformed {
        block_hash: *block_hash,
        what,
    };
    let block = rpc(config, "getblock", json!([block_hash.to_string(), 3]))?;
    let txs = block["tx"]
        .as_array()
        .ok_or(malformed("no transaction list"))?;
    let scripts: Vec<Vec<Vec<u8>>> = txs
        .iter()
        .map(|tx| {
            tx["vout"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(script)
                .collect()
        })
        .collect();
    let prev: [u8; 32] = block["previousblockhash"]
        .as_str()
        .and_then(|hex| const_hex::decode(hex).ok())
        .and_then(|mut bytes| {
            bytes.reverse();
            bytes.try_into().ok()
        })
        .unwrap_or([0; 32]);
    game_data(&scripts, &prev, |index| Ok(sats(&txs[index]["fee"])))
}

/// Reads one L1 block from an Esplora server, for a node with no L1 node beside it: the raw block, checked
/// against the hash asked for and its own merkle root, so the server cannot change what the block holds. The
/// one thing taken on its word is the fee of the block's BMM request, which a block does not commit to.
fn fetch_esplora(
    esplora: &str,
    block_hash: &bitcoin::BlockHash,
) -> Result<MainGameData, FetchError> {
    use std::io::Read as _;
    let base = esplora.trim_end_matches('/');
    let malformed = |what| FetchError::Malformed {
        block_hash: *block_hash,
        what,
    };
    let get = |path: String| {
        esplora_agent()
            .get(&format!("{base}{path}"))
            .timeout(Duration::from_secs(120))
            .call()
            .map_err(|e| FetchError::Esplora {
                path: path.clone(),
                message: e.to_string(),
            })
    };
    let mut raw = Vec::new();
    get(format!("/block/{block_hash}/raw"))?
        .into_reader()
        .take(64 << 20)
        .read_to_end(&mut raw)
        .map_err(|e| FetchError::Esplora {
            path: format!("/block/{block_hash}/raw"),
            message: e.to_string(),
        })?;
    let block: bitcoin::Block = bitcoin::consensus::deserialize(&raw)
        .map_err(|_| malformed("not a block"))?;
    if block.block_hash() != *block_hash {
        return Err(malformed("not the block asked for"));
    }
    if !block.check_merkle_root() {
        return Err(malformed("transactions do not match the merkle root"));
    }
    let scripts: Vec<Vec<Vec<u8>>> = block
        .txdata
        .iter()
        .map(|tx| {
            tx.output
                .iter()
                .map(|output| output.script_pubkey.to_bytes())
                .collect()
        })
        .collect();
    let prev = block.header.prev_blockhash.to_byte_array();
    game_data(&scripts, &prev, |index| {
        let txid = block.txdata[index].compute_txid();
        let tx: Value = get(format!("/tx/{txid}"))?.into_json().map_err(|e| {
            FetchError::Esplora {
                path: format!("/tx/{txid}"),
                message: e.to_string(),
            }
        })?;
        Ok(tx["fee"].as_u64())
    })
}

/// The game after a Sidepot block has processed its L1 batches, and what that block owes.
#[derive(Clone, Debug)]
pub struct Advance {
    pub game: Game,
    /// The cashouts of the processed batches, in order: the block's coinbase must end with exactly these.
    pub payouts: Vec<Output>,
}

impl Advance {
    pub fn game_hash(&self) -> [u8; 32] {
        game_hash(&self.game)
    }
}

fn credit_deposits(game: &mut Game, events: &[BlockEvent]) {
    for event in events {
        if let BlockEvent::Deposit(deposit) = event
            && let Some(player) = deposit.game_account
        {
            game.deposit(player, deposit.output.get_value().to_sat());
        }
    }
}

/// The configured activation height of coin deposits, if the game is on and it has one.
fn coin_deposits_height() -> Option<u32> {
    config().and_then(Config::coin_deposits_height)
}

/// Whether a Sidepot block whose BMM request names the L1 block `prev_main_hash` may hold game deposit outputs:
/// the game is on, coin deposits have an activation height, and the named block is at that height or above.
pub fn coin_deposits_active(
    rotxn: &RoTxn,
    archive: &Archive,
    prev_main_hash: bitcoin::BlockHash,
) -> Result<bool, archive::Error> {
    active_from(coin_deposits_height(), rotxn, archive, prev_main_hash)
}

fn active_from(
    activation: Option<u32>,
    rotxn: &RoTxn,
    archive: &Archive,
    prev_main_hash: bitcoin::BlockHash,
) -> Result<bool, archive::Error> {
    // Unset, nothing is read: the rule is off and costs nothing.
    let Some(activation) = activation else {
        return Ok(false);
    };
    let named = archive.get_main_header_info(rotxn, &prev_main_hash)?;
    Ok(named.height >= activation)
}

/// Whether the mempool takes a transaction with game deposit outputs now: only once the tip itself is a block
/// that could have held one (the L1 block the tip's BMM request names is at the activation height or above).
/// A block built on such a tip names that L1 block or a later one, so the transaction can go into the very next
/// block (the block builder still checks the block it builds, in case L1 reorganised). Before that, and with no
/// tip, such a transaction is refused rather than kept waiting.
pub fn coin_deposits_active_at_tip(
    rotxn: &RoTxn,
    archive: &Archive,
    state: &State,
) -> Result<bool, AdvanceError> {
    active_at_tip_from(coin_deposits_height(), rotxn, archive, state)
}

fn active_at_tip_from(
    activation: Option<u32>,
    rotxn: &RoTxn,
    archive: &Archive,
    state: &State,
) -> Result<bool, AdvanceError> {
    if activation.is_none() {
        return Ok(false);
    }
    let Some(tip) = state.try_get_tip(rotxn)? else {
        return Ok(false);
    };
    let named = archive.get_header(rotxn, tip)?.prev_main_hash;
    Ok(active_from(activation, rotxn, archive, named)?)
}

/// The mempool's rule for game deposit outputs, on top of [`State::validate_transaction`]: see
/// [`coin_deposits_active_at_tip`].
pub fn check_mempool_transaction(
    rotxn: &RoTxn,
    archive: &Archive,
    state: &State,
    transaction: &crate::types::Transaction,
) -> Result<(), AdvanceError> {
    if transaction.has_game_deposit()
        && !coin_deposits_active_at_tip(rotxn, archive, state)?
    {
        return Err(state::Error::GameDepositsNotActive.into());
    }
    Ok(())
}

/// Credits a block's game deposit outputs, in order, after everything else the block did to the game.
fn credit_coin_deposits(
    game: &mut Game,
    coin_deposits: &[([u8; 32], bitcoin::Amount)],
) -> Result<(), state::Error> {
    for (account, value) in coin_deposits {
        let balance = game.accounts.get(account).map_or(0, |a| a.balance);
        if balance.checked_add(value.to_sat()).is_none() {
            return Err(state::Error::GameDepositOverflow);
        }
        game.deposit(*account, value.to_sat());
    }
    Ok(())
}

/// The hash a block header commits to for a game state.
pub fn game_hash(game: &Game) -> [u8; 32] {
    let bytes =
        bincode::serialize(game).expect("a game state always serializes");
    blake3::hash(&bytes).into()
}

#[derive(Debug, thiserror::Error)]
pub enum AdvanceError {
    #[error(transparent)]
    Archive(#[from] archive::Error),
    #[error(transparent)]
    State(#[from] state::Error),
}

/// Runs the game for a Sidepot block built on `prev_side_hash` whose BMM request names the L1 block
/// `prev_main_hash` (so it is accepted, if at all, by an L1 block at that height plus one, H).
///
/// Forced inclusion: the block must process every L1 block from the one after the last its parent processed up
/// to H - 2, in height order. For each: deposits into game accounts are credited, then the block's batch of
/// entries is processed (or the block is passed over, if it holds only a coinbase), then its BMM result settles
/// the block bonus. The bonus goes to the producer named in the header of the Sidepot block that L1 block
/// accepted, if that block is an ancestor of this one; a commitment to an unknown or abandoned block earns
/// nothing.
///
/// Then the block's own game deposit outputs (`coin_deposits`: account key and value, in transaction order,
/// then output order, see [`crate::types::Body::game_deposits`]) are credited, so the game hash commits to them
/// and entries can spend them from the L1 blocks later Sidepot blocks process. A block may hold them only where
/// [`coin_deposits_active`]; otherwise this fails with [`state::Error::GameDepositsNotActive`].
///
/// Returns `None` while the game is off (and then takes no game deposits).
pub fn advance(
    rotxn: &RoTxn,
    archive: &Archive,
    state: &State,
    prev_main_hash: bitcoin::BlockHash,
    prev_side_hash: Option<BlockHash>,
    coin_deposits: &[([u8; 32], bitcoin::Amount)],
) -> Result<Option<Advance>, AdvanceError> {
    advance_with(
        config(),
        rotxn,
        archive,
        state,
        prev_main_hash,
        prev_side_hash,
        coin_deposits,
    )
}

/// [`advance`] for a given config, so that tests need not set the process-wide one.
fn advance_with(
    config: Option<&Config>,
    rotxn: &RoTxn,
    archive: &Archive,
    state: &State,
    prev_main_hash: bitcoin::BlockHash,
    prev_side_hash: Option<BlockHash>,
    coin_deposits: &[([u8; 32], bitcoin::Amount)],
) -> Result<Option<Advance>, AdvanceError> {
    let activation = config.and_then(Config::coin_deposits_height);
    if !coin_deposits.is_empty()
        && !active_from(activation, rotxn, archive, prev_main_hash)?
    {
        return Err(state::Error::GameDepositsNotActive.into());
    }
    let Some(config) = config else {
        return Ok(None);
    };
    // The game the parent block left. A block is not always built on the tip, so look the parent up.
    let parent_game = match prev_side_hash {
        Some(parent) => {
            let parent_height = archive.get_height(rotxn, parent)?;
            state.try_get_game_at(rotxn, parent_height)?
        }
        None => None,
    };
    let game = parent_game.unwrap_or_else(|| {
        Game::new(Params::default(), config.domain(), config.start_height)
    });
    // H - 2 is the parent of the block the BMM request names.
    let named = archive.get_main_header_info(rotxn, &prev_main_hash)?;
    let mut advance = if named.height == 0 {
        Advance {
            game,
            payouts: Vec::new(),
        }
    } else {
        let last = (named.prev_block_hash, named.height - 1);
        run(rotxn, archive, config, game, last, prev_side_hash)?
    };
    let () = credit_coin_deposits(&mut advance.game, coin_deposits)?;
    Ok(Some(advance))
}

/// The game as it will stand once every L1 block up to `main_tip` has been processed: the tip's game run on
/// over the L1 blocks no Sidepot block has processed yet. Not consensus state: an L1 reorg can still change it,
/// and a block bonus it shows goes only to blocks that stay in the chain. For showing a move as soon as its L1
/// block is mined, before the two blocks it takes to become part of a Sidepot block.
///
/// Returns `None` while the game is off.
pub fn preview(
    rotxn: &RoTxn,
    archive: &Archive,
    state: &State,
    main_tip: bitcoin::BlockHash,
) -> Result<Option<Advance>, AdvanceError> {
    let Some(config) = config() else {
        return Ok(None);
    };
    let game = state.try_get_game(rotxn)?.unwrap_or_else(|| {
        Game::new(Params::default(), config.domain(), config.start_height)
    });
    let tip = archive.get_main_header_info(rotxn, &main_tip)?;
    let side_tip = state.try_get_tip(rotxn)?;
    run(
        rotxn,
        archive,
        config,
        game,
        (main_tip, tip.height),
        side_tip,
    )
    .map(Some)
}

/// How many L1 blocks hold something for the next Sidepot block to settle: blocks the tip's game has not
/// processed, at most one below `main_tip` (the newest a block bid for now could process), that carry entries
/// or deposits into game accounts, or that open the game. A producer that bids only when this is above zero
/// pays for no empty Sidepot blocks.
///
/// Returns `None` while the game is off.
pub fn to_settle(
    rotxn: &RoTxn,
    archive: &Archive,
    state: &State,
    main_tip: bitcoin::BlockHash,
) -> Result<Option<u32>, AdvanceError> {
    let Some(config) = config() else {
        return Ok(None);
    };
    let processed = state
        .try_get_game(rotxn)?
        .map_or(config.start_height.saturating_sub(1), |game| game.height);
    let tip = archive.get_main_header_info(rotxn, &main_tip)?;
    let (mut hash, mut height) =
        (tip.prev_block_hash, tip.height.saturating_sub(1));
    let mut count = 0;
    while height > processed && hash != bitcoin::BlockHash::all_zeros() {
        let data = archive.get_main_game_data(rotxn, &hash)?;
        let info = archive.get_main_block_info(rotxn, &hash)?;
        let deposit = info.events.iter().any(|event| {
            matches!(event, BlockEvent::Deposit(deposit) if deposit.game_account.is_some())
        });
        if deposit
            || !data.decode_entries().is_empty()
            || height == config.start_height
        {
            count += 1;
        }
        hash = archive.get_main_header_info(rotxn, &hash)?.prev_block_hash;
        height -= 1;
    }
    Ok(Some(count))
}

/// How many L1 blocks hold ordinary sidechain business for the next Sidepot block: deposits that make a coin
/// (not ones into game accounts, which `to_settle` counts) and withdrawal bundle events, in the L1 blocks after
/// the one the sidechain tip was built on, up to `main_tip`. Looks back at most `PEG_LOOKBACK` blocks.
pub fn peg_waiting(
    rotxn: &RoTxn,
    archive: &Archive,
    state: &State,
    main_tip: bitcoin::BlockHash,
) -> Result<u32, AdvanceError> {
    const PEG_LOOKBACK: u32 = 4032;
    let connected = match state.try_get_tip(rotxn)? {
        // A block connects the peg data of the L1 blocks up to the one it was built on.
        Some(side_tip) => {
            Some(archive.get_header(rotxn, side_tip)?.prev_main_hash)
        }
        None => None,
    };
    let mut hash = main_tip;
    let mut count = 0;
    for _ in 0..PEG_LOOKBACK {
        if Some(hash) == connected || hash == bitcoin::BlockHash::all_zeros() {
            break;
        }
        let Some(info) = archive.try_get_main_block_info(rotxn, &hash)? else {
            break;
        };
        let waiting = info.events.iter().any(|event| match event {
            BlockEvent::Deposit(deposit) => deposit.game_account.is_none(),
            BlockEvent::WithdrawalBundle(_) => true,
        });
        if waiting {
            count += 1;
        }
        let Some(header) = archive.try_get_main_header_info(rotxn, &hash)?
        else {
            break;
        };
        hash = header.prev_block_hash;
    }
    Ok(count)
}

/// Runs `game` over the L1 blocks after the last it processed, up to and including `last` (a block hash and its
/// height), for a block whose parent is `prev_side_hash`.
///
/// Every game state this node computes, for a block it validates or builds and for a preview, comes from here,
/// and each L1 block is processed under `config.fork()`: the price step of an L1 block at or above the fork
/// height depends on the blocks left on the clock, and below it (or with no fork height) is the flat one.
fn run(
    rotxn: &RoTxn,
    archive: &Archive,
    config: &Config,
    mut game: Game,
    last: (bitcoin::BlockHash, u32),
    prev_side_hash: Option<BlockHash>,
) -> Result<Advance, AdvanceError> {
    let mut payouts = Vec::new();
    // L1 blocks to process, newest first.
    let mut pending = Vec::new();
    let (mut hash, mut height) = last;
    while height > game.height {
        pending.push((hash, height));
        hash = archive.get_main_header_info(rotxn, &hash)?.prev_block_hash;
        if height == 0 {
            break;
        }
        height -= 1;
    }
    for (hash, height) in pending.into_iter().rev() {
        let data = archive.get_main_game_data(rotxn, &hash)?;
        let info = archive.get_main_block_info(rotxn, &hash)?;
        if height == config.start_height {
            // Deposits into game accounts made before the game began (back to the block that mined the slot
            // proposal, before which the slot could hold nothing) are credited as it begins.
            let mut early = archive.get_main_header_info(rotxn, &hash)?;
            while early.prev_block_hash != bitcoin::BlockHash::all_zeros()
                && early.block_hash.to_byte_array() != config.anchor
            {
                let early_hash = early.prev_block_hash;
                let early_info =
                    archive.get_main_block_info(rotxn, &early_hash)?;
                credit_deposits(&mut game, &early_info.events);
                early = archive.get_main_header_info(rotxn, &early_hash)?;
            }
        }
        credit_deposits(&mut game, &info.events);
        if data.is_empty_block() {
            game.process_empty(height);
        } else {
            let report = game.process_batch(
                height,
                &data.decode_entries(),
                &config.fork(),
            );
            payouts.extend(report.payouts.into_iter().map(|(dest, sats)| {
                Output {
                    address: Address(dest),
                    content: OutputContent::Value(bitcoin::Amount::from_sat(
                        sats,
                    )),
                }
            }));
        }
        let producer = match (info.bmm_commitment, prev_side_hash) {
            (Some(accepted), Some(parent)) => {
                match archive.try_get_header(rotxn, accepted)? {
                    Some(header)
                        if archive
                            .is_descendant(rotxn, accepted, parent)? =>
                    {
                        Some(header.producer)
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        let bmm = producer
            .zip(data.bmm_bid)
            .map(|(producer, bid)| Bmm { producer, bid });
        game.on_bmm(bmm);
    }
    Ok(Advance { game, payouts })
}

#[cfg(test)]
mod test {
    use bitcoin::{
        hashes::Hash as _,
        secp256k1::{Keypair, SECP256K1, SecretKey},
    };
    use sidepot_core::Entry;

    use super::{
        AdvanceError, Config, MainGameData, active_at_tip_from, advance_with,
        credit_coin_deposits, game_hash,
    };
    use crate::{
        archive::{Archive, test::main_header_info},
        state::{self, State},
        types::{
            Address, Header, MerkleRoot, Output, OutputContent,
            proto::mainchain::BlockInfo,
        },
    };

    const START: u32 = 2;
    const ACTIVATION: u32 = 4;
    const CASHOUT_DEST: [u8; 20] = [9; 20];

    fn config(coin_deposits_height: Option<u32>) -> Config {
        config_with(coin_deposits_height, None)
    }

    /// A config with the fork at `fork_height`, and coin deposits at `coin_deposits_height` instead if given.
    fn config_with(
        fork_height: Option<u32>,
        coin_deposits_height_override: Option<u32>,
    ) -> Config {
        Config {
            start_height: START,
            // the game's first block itself, so no earlier deposits are looked for
            anchor: main_header_info(START).block_hash.to_byte_array(),
            l1_rpc_url: String::new(),
            l1_esplora_url: None,
            l1_rpc_cookie: None,
            l1_rpc_userpass: None,
            producer: [0; 32],
            fork_height,
            coin_deposits_height_override,
        }
    }

    fn main_hash(height: u32) -> bitcoin::BlockHash {
        main_header_info(height).block_hash
    }

    fn sat(sats: u64) -> bitcoin::Amount {
        bitcoin::Amount::from_sat(sats)
    }

    struct Fixture {
        _temp_dir: temp_dir::TempDir,
        env: sneed::Env,
        archive: Archive,
        state: State,
        player: Keypair,
    }

    impl Fixture {
        /// An L1 chain of heights 0 to 7. Blocks 3 and 5 hold the same entry: `player` cashes out everything.
        fn new(name: &str) -> anyhow::Result<Self> {
            let cashout = Entry::cashout(
                &Self::player(),
                &config(None).domain(),
                0,
                CASHOUT_DEST,
                1,
                1000,
            )
            .encode();
            Self::with_blocks(name, 7, |height| {
                (height == 3 || height == 5).then(|| vec![cashout.clone()])
            })
        }

        fn player() -> Keypair {
            Keypair::from_secret_key(
                SECP256K1,
                &SecretKey::from_slice(&[0x42; 32]).unwrap(),
            )
        }

        /// An L1 chain of heights 0 to `tip`. `entries` gives the entries of a block that holds a transaction
        /// besides its coinbase, or `None` for a block with only its coinbase (which does not tick the clock).
        fn with_blocks(
            name: &str,
            tip: u32,
            entries: impl Fn(u32) -> Option<Vec<Vec<u8>>>,
        ) -> anyhow::Result<Self> {
            let temp_dir = temp_dir::TempDir::with_prefix(format!(
                "thunder-{name}-{}",
                std::process::id()
            ))?;
            let mut opts = heed::EnvOpenOptions::new();
            opts.map_size(64 * 1024 * 1024)
                .max_dbs(Archive::NUM_DBS + State::NUM_DBS);
            let env = unsafe { sneed::Env::open(&opts, temp_dir.path()) }?;
            let archive = Archive::new(&env)?;
            let state = State::new(&env)?;
            let player = Self::player();
            let mut rwtxn = env.write_txn()?;
            for height in 0..=tip {
                let info = main_header_info(height);
                archive.put_main_header_info(&mut rwtxn, &info)?;
                archive.put_main_block_info(
                    &mut rwtxn,
                    info.block_hash,
                    &BlockInfo {
                        bmm_commitment: None,
                        events: Vec::new(),
                    },
                )?;
                let data = match entries(height) {
                    Some(entries) => MainGameData {
                        n_tx: 2,
                        entries,
                        bmm_bid: None,
                    },
                    None => MainGameData {
                        n_tx: 1,
                        entries: Vec::new(),
                        bmm_bid: None,
                    },
                };
                archive.put_main_game_data(
                    &mut rwtxn,
                    info.block_hash,
                    &data,
                )?;
            }
            rwtxn.commit()?;
            Ok(Self {
                _temp_dir: temp_dir,
                env,
                archive,
                state,
                player,
            })
        }

        fn player_key(&self) -> [u8; 32] {
            self.player.x_only_public_key().0.serialize()
        }

        fn advance(
            &self,
            config: Option<&Config>,
            named_height: u32,
            parent: Option<crate::types::BlockHash>,
            coin_deposits: &[([u8; 32], bitcoin::Amount)],
        ) -> Result<Option<super::Advance>, AdvanceError> {
            let rotxn = self.env.read_txn().unwrap();
            advance_with(
                config,
                &rotxn,
                &self.archive,
                &self.state,
                main_hash(named_height),
                parent,
                coin_deposits,
            )
        }
    }

    fn not_active<T: std::fmt::Debug>(result: Result<T, AdvanceError>) -> bool {
        matches!(
            result,
            Err(AdvanceError::State(state::Error::GameDepositsNotActive))
        )
    }

    /// The block's game deposits are credited after its L1 batches, in order, and the game hash commits to
    /// them; a later block's L1 batches can spend them.
    #[test]
    fn a_failed_esplora_read_is_tried_again() {
        let failing = |failures: u32, malformed: bool| {
            let tries = std::cell::Cell::new(0);
            let result = super::retry_esplora(&[super::Duration::ZERO; 3], || {
                tries.set(tries.get() + 1);
                if tries.get() > failures {
                    Ok(())
                } else if malformed {
                    Err(super::FetchError::Malformed {
                        block_hash: bitcoin::BlockHash::all_zeros(),
                        what: "test",
                    })
                } else {
                    Err(super::FetchError::Esplora {
                        path: String::new(),
                        message: String::new(),
                    })
                }
            });
            (result.is_ok(), tries.get())
        };
        assert_eq!(failing(0, false), (true, 1));
        assert_eq!(failing(3, false), (true, 4));
        assert_eq!(failing(4, false), (false, 4));
        assert_eq!(failing(1, true), (false, 1));
    }

    #[test]
    fn coin_deposits_are_credited_after_the_l1_batches() -> anyhow::Result<()> {
        let fixture = Fixture::new("game-coin-deposits-credited")?;
        let player = fixture.player_key();
        let other = [0x22; 32];
        let on = config(Some(ACTIVATION));

        // A block naming L1 block 4 processes L1 blocks 2 and 3. Block 3 holds the player's cashout.
        let plain = fixture.advance(Some(&on), 4, None, &[])?.unwrap();
        anyhow::ensure!(plain.game.height == 3);
        anyhow::ensure!(plain.payouts.is_empty());
        anyhow::ensure!(plain.game.total() == 0);

        let deposits = [(player, sat(5000)), (other, sat(7)), (player, sat(1))];
        let funded = fixture.advance(Some(&on), 4, None, &deposits)?.unwrap();
        // The cashout in L1 block 3 ran first, against an empty account: nothing was paid.
        anyhow::ensure!(funded.payouts.is_empty());
        anyhow::ensure!(funded.game.height == 3);
        anyhow::ensure!(funded.game.balance(&player) == 5001);
        anyhow::ensure!(funded.game.balance(&other) == 7);
        anyhow::ensure!(funded.game.total() == 5008);
        // Exactly the plain game with the credits applied in order, and the hash commits to them.
        let mut expected = plain.game.clone();
        expected.deposit(player, 5000);
        expected.deposit(other, 7);
        expected.deposit(player, 1);
        anyhow::ensure!(funded.game_hash() == game_hash(&expected));
        anyhow::ensure!(funded.game_hash() != plain.game_hash());
        let mut partial = plain.game.clone();
        partial.deposit(player, 5000);
        partial.deposit(other, 7);
        anyhow::ensure!(funded.game_hash() != game_hash(&partial));

        // Store that block and its game, then build on it: a block naming L1 block 6 processes L1 blocks 4
        // and 5, and the cashout in block 5 now pays out the credited balance.
        let header = Header {
            producer: [0; 32],
            game_hash: funded.game_hash(),
            merkle_root: MerkleRoot::from([1; 32]),
            prev_side_hash: None,
            prev_main_hash: main_hash(4),
            roots: Vec::new(),
        };
        let mut rwtxn = fixture.env.write_txn()?;
        fixture.archive.put_header(&mut rwtxn, &header)?;
        fixture
            .state
            .game_snapshots
            .put(&mut rwtxn, &0, &funded.game)?;
        rwtxn.commit()?;
        let next = fixture
            .advance(Some(&on), 6, Some(header.hash()), &[(other, sat(3))])?
            .unwrap();
        anyhow::ensure!(next.game.height == 5);
        anyhow::ensure!(
            next.payouts
                == vec![Output {
                    address: Address(CASHOUT_DEST),
                    content: OutputContent::Value(sat(5001)),
                }]
        );
        anyhow::ensure!(next.game.balance(&player) == 0);
        anyhow::ensure!(next.game.balance(&other) == 10);
        // The game's total moved only by the deposits and the cashout.
        anyhow::ensure!(next.game.total() == 5008 + 3 - 5001);
        Ok(())
    }

    #[test]
    fn coin_deposits_need_the_activation_height() -> anyhow::Result<()> {
        let fixture = Fixture::new("game-coin-deposits-activation")?;
        let deposits = [(fixture.player_key(), sat(5000))];
        let on = config(Some(ACTIVATION));
        let off = config(None);
        // The named L1 block is below the activation height: invalid. At it or above: valid.
        anyhow::ensure!(not_active(fixture.advance(
            Some(&on),
            3,
            None,
            &deposits
        )));
        anyhow::ensure!(
            fixture.advance(Some(&on), 4, None, &deposits)?.is_some()
        );
        anyhow::ensure!(
            fixture.advance(Some(&on), 5, None, &deposits)?.is_some()
        );
        // No activation height, or no game at all: never valid.
        for height in [3, 4, 7] {
            anyhow::ensure!(not_active(fixture.advance(
                Some(&off),
                height,
                None,
                &deposits
            )));
            anyhow::ensure!(not_active(
                fixture.advance(None, height, None, &deposits)
            ));
        }
        // A block without game deposits gives the same game whatever the setting.
        for height in [3, 4, 7] {
            let with = fixture.advance(Some(&on), height, None, &[])?.unwrap();
            let without =
                fixture.advance(Some(&off), height, None, &[])?.unwrap();
            anyhow::ensure!(with.game_hash() == without.game_hash());
            anyhow::ensure!(with.payouts == without.payouts);
        }
        anyhow::ensure!(fixture.advance(None, 4, None, &[])?.is_none());
        // The mempool's rule needs a tip; there is none here.
        let rotxn = fixture.env.read_txn()?;
        anyhow::ensure!(!active_at_tip_from(
            Some(0),
            &rotxn,
            &fixture.archive,
            &fixture.state
        )?);
        Ok(())
    }

    /// Stores `advance` as Sidepot block 0, naming L1 block `named`, and returns its hash to build on.
    fn store_first_block(
        fixture: &Fixture,
        advance: &super::Advance,
        named: u32,
    ) -> anyhow::Result<crate::types::BlockHash> {
        let header = Header {
            producer: [0; 32],
            game_hash: advance.game_hash(),
            merkle_root: MerkleRoot::from([1; 32]),
            prev_side_hash: None,
            prev_main_hash: main_hash(named),
            roots: Vec::new(),
        };
        let mut rwtxn = fixture.env.write_txn()?;
        fixture.archive.put_header(&mut rwtxn, &header)?;
        fixture
            .state
            .game_snapshots
            .put(&mut rwtxn, &0, &advance.game)?;
        rwtxn.commit()?;
        Ok(header.hash())
    }

    fn buy(nonce: u64) -> Vec<u8> {
        Entry::buy(
            &Fixture::player(),
            &config(None).domain(),
            1,
            1,
            u64::MAX,
            nonce,
            u32::MAX,
        )
        .encode()
    }

    /// The fork height reaches the rules with every L1 block processed: blocks below it step the price by the
    /// flat 1% and leave the same game hash as a node with no fork height; from it on the step follows the
    /// blocks left. Coin deposits can be given their own, earlier height (as on the regtest chain).
    #[test]
    fn the_price_fork_applies_from_its_l1_height() -> anyhow::Result<()> {
        // L1 blocks 4, 5 and 6 each hold a buy of one key; 2, 3 and 7 hold only a coinbase. The clock ticks at
        // 4, 5 and 6, which count 144, 143 and 142 blocks left. A Sidepot block naming L1 block N processes
        // the L1 blocks up to N - 1.
        let fixture = Fixture::with_blocks("game-price-fork", 8, |height| {
            (4..=6).contains(&height).then(|| vec![buy(u64::from(height))])
        })?;
        let player = fixture.player_key();
        let fund = [(player, sat(100_000_000))];
        // Coin deposits from L1 block 4 in each; the price rule never, from L1 block 6, and from L1 block 4.
        let no_fork = config_with(None, Some(4));
        let fork_at_6 = config_with(Some(6), Some(4));
        let fork_at_4 = config_with(Some(4), None);
        anyhow::ensure!(no_fork.fork() == sidepot_core::Fork::OFF);
        anyhow::ensure!(no_fork.coin_deposits_height() == Some(4));
        anyhow::ensure!(fork_at_6.fork().price_height == Some(6));
        anyhow::ensure!(fork_at_6.coin_deposits_height() == Some(4));
        anyhow::ensure!(fork_at_4.fork().price_height == Some(4));
        anyhow::ensure!(fork_at_4.coin_deposits_height() == Some(4));
        anyhow::ensure!(config_with(None, None).coin_deposits_height() == None);

        // Sidepot block 0 names L1 block 4, processes L1 blocks 2 and 3 and funds the player. The same block
        // under every config.
        let first = fixture.advance(Some(&no_fork), 4, None, &fund)?.unwrap();
        for config in [&fork_at_6, &fork_at_4] {
            let same = fixture.advance(Some(config), 4, None, &fund)?.unwrap();
            anyhow::ensure!(same.game_hash() == first.game_hash());
        }
        let parent = Some(store_first_block(&fixture, &first, 4)?);
        let price = |config: &Config, named: u32| {
            fixture
                .advance(Some(config), named, parent, &[])
                .map(|advance| advance.unwrap())
        };
        // Naming L1 block 5, so up to L1 block 4: one buy with a full round left, 1% under either rule.
        let (old, at_6, at_4) =
            (price(&no_fork, 5)?, price(&fork_at_6, 5)?, price(&fork_at_4, 5)?);
        anyhow::ensure!(old.game.height == 4 && old.game.price == 1_010_000);
        anyhow::ensure!(at_6.game_hash() == old.game_hash());
        anyhow::ensure!(at_4.game_hash() == old.game_hash());
        // Naming L1 block 6, so up to L1 block 5: below a fork height of 6 nothing changes. With the fork at 4 the buy in L1 block
        // 5 has 143 left: 10,000 + 20,000 * 1 / 138 = 10,144 ppm.
        let (old, at_6, at_4) =
            (price(&no_fork, 6)?, price(&fork_at_6, 6)?, price(&fork_at_4, 6)?);
        anyhow::ensure!(old.game.height == 5 && old.game.price == 1_020_100);
        anyhow::ensure!(at_6.game_hash() == old.game_hash());
        anyhow::ensure!(at_4.game.price == 1_020_245);
        anyhow::ensure!(at_4.game_hash() != old.game_hash());
        // Naming L1 block 7, so up to L1 block 6, which has 142 left: 10,289 ppm where the fork is active.
        let (old, at_6, at_4) =
            (price(&no_fork, 7)?, price(&fork_at_6, 7)?, price(&fork_at_4, 7)?);
        anyhow::ensure!(old.game.height == 6 && old.game.price == 1_030_301);
        anyhow::ensure!(at_6.game.price == 1_030_595);
        anyhow::ensure!(at_6.game_hash() != old.game_hash());
        anyhow::ensure!(at_4.game.price == 1_030_742);
        // Nothing else about the buys differs: same clock, deadline and keys.
        for advance in [&at_6, &at_4] {
            let (game, old) = (&advance.game, &old.game);
            anyhow::ensure!(game.clock == 3 && game.clock == old.clock);
            anyhow::ensure!(game.deadline == old.deadline);
            anyhow::ensure!(game.accounts[&player].keys == 3);
            anyhow::ensure!(game.total() == old.total());
        }
        Ok(())
    }

    /// Through the node's own path, a buy with 7 blocks left takes the ramp's last step and one with 6 left
    /// the final stretch's 10%.
    #[test]
    fn the_final_stretch_steps_ten_percent() -> anyhow::Result<()> {
        // Every L1 block from 4 holds a transaction, so block h is tick h - 3 and counts 148 - h blocks left:
        // 7 at L1 block 141 and 6 at 142. Those two hold a buy.
        let fixture =
            Fixture::with_blocks("game-final-stretch", 143, |height| {
                (height >= 4).then(|| match height {
                    141 | 142 => vec![buy(u64::from(height))],
                    _ => Vec::new(),
                })
            })?;
        let fund = [(fixture.player_key(), sat(100_000_000))];
        let fork = config_with(Some(4), None);
        let no_fork = config_with(None, Some(4));
        let first = fixture.advance(Some(&fork), 4, None, &fund)?.unwrap();
        let parent = Some(store_first_block(&fixture, &first, 4)?);
        let at = |config: &Config, named: u32| {
            fixture
                .advance(Some(config), named, parent, &[])
                .map(|advance| advance.unwrap().game)
        };
        // A Sidepot block naming L1 block N processes up to N - 1. Before the buys the state shows 8 left and
        // says what the next buy would meet.
        let game = at(&fork, 141)?;
        anyhow::ensure!(game.height == 140 && game.deadline - game.clock == 8);
        let next = game.next_buy(&fork.fork());
        anyhow::ensure!((next.left, next.step_ppm) == (7, 29_855));
        anyhow::ensure!(game.next_buy(&no_fork.fork()).step_ppm == 10_000);
        let game = at(&fork, 142)?;
        anyhow::ensure!(game.height == 141 && game.price == 1_029_855);
        let next = game.next_buy(&fork.fork());
        anyhow::ensure!((next.left, next.step_ppm) == (6, 100_000));
        anyhow::ensure!(next.price_after == 1_132_840);
        let game = at(&fork, 143)?;
        anyhow::ensure!(game.height == 142 && game.price == 1_132_840);
        // The buy with 6 left moved the deadline to 6 past its block, as before the fork.
        anyhow::ensure!(game.deadline - game.clock == 6);
        let old = at(&no_fork, 143)?;
        anyhow::ensure!(old.price == 1_020_100);
        anyhow::ensure!((old.deadline, old.clock) == (game.deadline, game.clock));
        Ok(())
    }

    #[test]
    fn a_credit_that_overflows_is_refused() {
        let mut game = sidepot_core::Game::new(
            sidepot_core::Params::default(),
            config(None).domain(),
            START,
        );
        let account = [0x22; 32];
        assert!(
            credit_coin_deposits(&mut game, &[(account, sat(u64::MAX - 1))])
                .is_ok()
        );
        assert!(credit_coin_deposits(&mut game, &[(account, sat(1))]).is_ok());
        assert!(matches!(
            credit_coin_deposits(&mut game, &[(account, sat(1))]),
            Err(state::Error::GameDepositOverflow)
        ));
        assert_eq!(game.balance(&account), u64::MAX);
    }
}
