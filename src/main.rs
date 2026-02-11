use std::fs;
use std::io::Write as IoWrite;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

use clap::Parser;
use ethers::prelude::*;
use ethers::signers::coins_bip39::English;
use ethers::utils::format_units;
use futures::stream::{self, StreamExt};
use rayon::prelude::*;

const DEFAULT_ETH_RPC: &str =
    "https://eth-mainnet.g.alchemy.com/v2/_la8rBjNfaXB9SJvQF2EsdBdsO-J1p1J";
const DEFAULT_BASE_RPC: &str =
    "https://base-mainnet.g.alchemy.com/v2/_la8rBjNfaXB9SJvQF2EsdBdsO-J1p1J";
const DEFAULT_ARB_RPC: &str =
    "https://arb-mainnet.g.alchemy.com/v2/_la8rBjNfaXB9SJvQF2EsdBdsO-J1p1J";

const PRICE_URLS: &[(&str, &str)] = &[
    ("CryptoCompare", "https://min-api.cryptocompare.com/data/price?fsym=ETH&tsyms=USD"),
    ("CoinGecko", "https://api.coingecko.com/api/v3/simple/price?ids=ethereum&vs_currencies=usd"),
];

#[derive(Parser, Debug)]
#[command(name = "eth-address-finder")]
#[command(about = "Fast Ethereum address finder and balance checker")]
struct Args {
    /// Path to mnemonics file
    #[arg(short = 'f', long, default_value = "mnemonics.txt")]
    file: String,

    /// Number of mnemonics to process (default: all)
    #[arg(short = 'n', long)]
    count: Option<usize>,

    /// Find a specific Ethereum address (case-insensitive)
    #[arg(long)]
    find: Option<String>,

    /// Output file for results
    #[arg(short = 'o', long, default_value = "results.txt")]
    output: String,

    /// Number of derivation indices to check per mnemonic (0..d)
    #[arg(short = 'd', long, default_value_t = 1)]
    derivations: u32,

    /// Ethereum RPC URL
    #[arg(long, default_value = DEFAULT_ETH_RPC)]
    eth_rpc: String,

    /// Base RPC URL
    #[arg(long, default_value = DEFAULT_BASE_RPC)]
    base_rpc: String,

    /// Arbitrum RPC URL
    #[arg(long, default_value = DEFAULT_ARB_RPC)]
    arb_rpc: String,

    /// Max concurrent RPC requests
    #[arg(long, default_value_t = 20)]
    concurrency: usize,
}

#[derive(Clone, Debug)]
struct DerivedKey {
    mnemonic: String,
    address: Address,
    private_key: String,
    index: u32,
}

struct BalanceResult {
    key: DerivedKey,
    eth_balance: U256,
    base_balance: U256,
    arb_balance: U256,
}

fn derive_keys_from_mnemonic(mnemonic: &str, max_index: u32) -> Vec<DerivedKey> {
    (0..max_index)
        .filter_map(|idx| {
            let wallet = MnemonicBuilder::<English>::default()
                .phrase(mnemonic)
                .index(idx)
                .ok()?
                .build()
                .ok()?;
            let address = wallet.address();
            let pk_bytes = wallet.signer().to_bytes();
            Some(DerivedKey {
                mnemonic: mnemonic.to_string(),
                address,
                private_key: format!("0x{}", hex::encode(pk_bytes)),
                index: idx,
            })
        })
        .collect()
}

fn fmt_balance(wei: U256) -> String {
    if wei.is_zero() {
        return "0".to_string();
    }
    format_units(wei, 18).unwrap_or_else(|_| "error".to_string())
}

fn wei_to_f64(wei: U256) -> f64 {
    let s = format_units(wei, 18).unwrap_or_else(|_| "0".to_string());
    s.parse::<f64>().unwrap_or(0.0)
}

fn fmt_usd(wei: U256, eth_price: f64) -> String {
    let eth = wei_to_f64(wei);
    let usd = eth * eth_price;
    if usd < 0.01 && usd > 0.0 {
        format!("${:.4}", usd)
    } else {
        format!("${:.2}", usd)
    }
}

async fn fetch_eth_price() -> f64 {
    let client = reqwest::Client::new();

    for (name, url) in PRICE_URLS {
        let resp = client
            .get(*url)
            .header("Accept", "application/json")
            .send()
            .await;

        match resp {
            Ok(r) => {
                if let Ok(json) = r.json::<serde_json::Value>().await {
                    // CryptoCompare: {"USD": 1234.56}
                    if let Some(price) = json["USD"].as_f64() {
                        eprintln!("Price source: {}", name);
                        return price;
                    }
                    // CoinGecko: {"ethereum": {"usd": 1234.56}}
                    if let Some(price) = json["ethereum"]["usd"].as_f64() {
                        eprintln!("Price source: {}", name);
                        return price;
                    }
                }
            }
            Err(e) => {
                eprintln!("Warning: {} failed: {}", name, e);
            }
        }
    }
    0.0
}

async fn get_balances(
    address: Address,
    eth_provider: &Provider<Http>,
    base_provider: &Provider<Http>,
    arb_provider: &Provider<Http>,
) -> (U256, U256, U256) {
    let (eth, base, arb) = tokio::join!(
        eth_provider.get_balance(address, None),
        base_provider.get_balance(address, None),
        arb_provider.get_balance(address, None),
    );
    (
        eth.unwrap_or_default(),
        base.unwrap_or_default(),
        arb.unwrap_or_default(),
    )
}

fn total_usd(eth_bal: U256, base_bal: U256, arb_bal: U256, eth_price: f64) -> f64 {
    (wei_to_f64(eth_bal) + wei_to_f64(base_bal) + wei_to_f64(arb_bal)) * eth_price
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let start = Instant::now();

    // Read mnemonics
    let content = fs::read_to_string(&args.file)
        .map_err(|e| format!("Failed to read '{}': {}", args.file, e))?;
    let mnemonics: Vec<&str> = content
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect();

    let total = mnemonics.len();
    let count = args.count.unwrap_or(total).min(total);
    let mnemonics = &mnemonics[..count];

    eprintln!(
        "Loaded {} mnemonics from '{}' (processing {})",
        total, args.file, count
    );

    // Fetch ETH price
    eprintln!("Fetching ETH/USD price from CoinGecko...");
    let eth_price = fetch_eth_price().await;
    if eth_price > 0.0 {
        eprintln!("ETH price: ${:.2}", eth_price);
    } else {
        eprintln!("Warning: could not fetch ETH price, USD values will show $0.00");
    }

    if let Some(ref target) = args.find {
        // ========== FIND MODE ==========
        let target_addr: Address = target
            .parse()
            .map_err(|_| format!("Invalid Ethereum address: {}", target))?;

        eprintln!(
            "Searching for {:?} across {} mnemonics ({} derivations each)...",
            target_addr, count, args.derivations
        );

        let processed = Arc::new(AtomicUsize::new(0));
        let total_keys = count * args.derivations as usize;

        let found: Vec<DerivedKey> = mnemonics
            .par_iter()
            .flat_map_iter(|m| {
                let keys = derive_keys_from_mnemonic(m, args.derivations);
                let n = processed.fetch_add(keys.len(), Ordering::Relaxed);
                if n % 100 == 0 || n + keys.len() >= total_keys {
                    eprint!("\rDerived {}/{} keys...", n + keys.len(), total_keys);
                }
                keys
            })
            .filter(|dk| dk.address == target_addr)
            .collect();

        eprintln!();

        if found.is_empty() {
            eprintln!("Address {:?} NOT found in any mnemonic.", target_addr);
        } else {
            eprintln!("FOUND {} match(es)! Checking balances...", found.len());

            let eth_provider = Provider::<Http>::try_from(&args.eth_rpc)?;
            let base_provider = Provider::<Http>::try_from(&args.base_rpc)?;
            let arb_provider = Provider::<Http>::try_from(&args.arb_rpc)?;

            let mut file = fs::File::create(&args.output)?;
            writeln!(file, "=== Address Search Results ===")?;
            writeln!(file, "Target: {:?}", target_addr)?;
            writeln!(file, "ETH/USD: ${:.2}", eth_price)?;
            writeln!(file)?;

            for dk in &found {
                let (eth_bal, base_bal, arb_bal) =
                    get_balances(dk.address, &eth_provider, &base_provider, &arb_provider).await;
                let total = total_usd(eth_bal, base_bal, arb_bal, eth_price);

                writeln!(file, "Address:     {:?}", dk.address)?;
                writeln!(file, "Private Key: {}", dk.private_key)?;
                writeln!(file, "Mnemonic:    {}", dk.mnemonic)?;
                writeln!(file, "Path:        m/44'/60'/0'/0/{}", dk.index)?;
                writeln!(file, "ETH:         {} ETH ({})", fmt_balance(eth_bal), fmt_usd(eth_bal, eth_price))?;
                writeln!(file, "BASE:        {} ETH ({})", fmt_balance(base_bal), fmt_usd(base_bal, eth_price))?;
                writeln!(file, "ARB:         {} ETH ({})", fmt_balance(arb_bal), fmt_usd(arb_bal, eth_price))?;
                writeln!(file, "TOTAL:       ${:.2}", total)?;
                writeln!(file, "---")?;

                println!("Address:     {:?}", dk.address);
                println!("Private Key: {}", dk.private_key);
                println!("Mnemonic:    {}", dk.mnemonic);
                println!("Path:        m/44'/60'/0'/0/{}", dk.index);
                println!("ETH:         {} ETH ({})", fmt_balance(eth_bal), fmt_usd(eth_bal, eth_price));
                println!("BASE:        {} ETH ({})", fmt_balance(base_bal), fmt_usd(base_bal, eth_price));
                println!("ARB:         {} ETH ({})", fmt_balance(arb_bal), fmt_usd(arb_bal, eth_price));
                println!("TOTAL:       ${:.2}", total);
            }
            eprintln!("Results saved to {}", args.output);
        }
    } else {
        // ========== BALANCE CHECK MODE ==========
        eprintln!(
            "Deriving keys ({} derivation(s) per mnemonic)...",
            args.derivations
        );

        let all_keys: Vec<DerivedKey> = mnemonics
            .par_iter()
            .flat_map_iter(|m| derive_keys_from_mnemonic(m, args.derivations))
            .collect();

        eprintln!(
            "Derived {} addresses. Checking balances (concurrency={})...",
            all_keys.len(),
            args.concurrency
        );

        let eth_provider = Arc::new(Provider::<Http>::try_from(&args.eth_rpc)?);
        let base_provider = Arc::new(Provider::<Http>::try_from(&args.base_rpc)?);
        let arb_provider = Arc::new(Provider::<Http>::try_from(&args.arb_rpc)?);
        let total_keys = all_keys.len();

        let results: Vec<BalanceResult> = stream::iter(all_keys.into_iter().enumerate())
            .map(|(i, key)| {
                let eth_p = eth_provider.clone();
                let base_p = base_provider.clone();
                let arb_p = arb_provider.clone();
                async move {
                    let (eth_bal, base_bal, arb_bal) =
                        get_balances(key.address, &eth_p, &base_p, &arb_p).await;

                    let has_bal =
                        !eth_bal.is_zero() || !base_bal.is_zero() || !arb_bal.is_zero();

                    if has_bal {
                        let total = total_usd(eth_bal, base_bal, arb_bal, eth_price);
                        eprintln!(
                            "[{}/{}] {:?} | ETH: {} ({}) | BASE: {} ({}) | ARB: {} ({}) | TOTAL: ${:.2} <<<",
                            i + 1, total_keys, key.address,
                            fmt_balance(eth_bal), fmt_usd(eth_bal, eth_price),
                            fmt_balance(base_bal), fmt_usd(base_bal, eth_price),
                            fmt_balance(arb_bal), fmt_usd(arb_bal, eth_price),
                            total,
                        );
                    } else {
                        eprintln!(
                            "[{}/{}] {:?} | no balance",
                            i + 1, total_keys, key.address,
                        );
                    }

                    BalanceResult {
                        key,
                        eth_balance: eth_bal,
                        base_balance: base_bal,
                        arb_balance: arb_bal,
                    }
                }
            })
            .buffer_unordered(args.concurrency)
            .collect()
            .await;

        // Write results to file
        let mut file = fs::File::create(&args.output)?;
        writeln!(file, "=== ETH Address Finder Results ===")?;
        writeln!(file, "ETH/USD: ${:.2}", eth_price)?;
        writeln!(file)?;

        let mut with_balance = 0;
        let mut grand_total_usd = 0.0_f64;

        // First write all addresses with balance
        writeln!(file, "--- ADDRESSES WITH BALANCE ---")?;
        writeln!(file)?;
        for r in &results {
            let has_bal =
                !r.eth_balance.is_zero() || !r.base_balance.is_zero() || !r.arb_balance.is_zero();
            if has_bal {
                with_balance += 1;
                let addr_total = total_usd(r.eth_balance, r.base_balance, r.arb_balance, eth_price);
                grand_total_usd += addr_total;

                writeln!(file, "Address:     {:?}", r.key.address)?;
                writeln!(file, "Private Key: {}", r.key.private_key)?;
                writeln!(file, "Mnemonic:    {}", r.key.mnemonic)?;
                writeln!(file, "Path:        m/44'/60'/0'/0/{}", r.key.index)?;
                writeln!(file, "ETH:         {} ETH ({})", fmt_balance(r.eth_balance), fmt_usd(r.eth_balance, eth_price))?;
                writeln!(file, "BASE:        {} ETH ({})", fmt_balance(r.base_balance), fmt_usd(r.base_balance, eth_price))?;
                writeln!(file, "ARB:         {} ETH ({})", fmt_balance(r.arb_balance), fmt_usd(r.arb_balance, eth_price))?;
                writeln!(file, "TOTAL:       ${:.2}", addr_total)?;
                writeln!(file, "---")?;
            }
        }

        // Then write all addresses without balance
        writeln!(file)?;
        writeln!(file, "--- ADDRESSES WITHOUT BALANCE ---")?;
        writeln!(file)?;
        for r in &results {
            let has_bal =
                !r.eth_balance.is_zero() || !r.base_balance.is_zero() || !r.arb_balance.is_zero();
            if !has_bal {
                writeln!(file, "Address:     {:?}", r.key.address)?;
                writeln!(file, "Private Key: {}", r.key.private_key)?;
                writeln!(file, "Mnemonic:    {}", r.key.mnemonic)?;
                writeln!(file, "Path:        m/44'/60'/0'/0/{}", r.key.index)?;
                writeln!(file, "---")?;
            }
        }

        writeln!(file)?;
        writeln!(file, "================================")?;
        writeln!(file, "Total addresses: {}", results.len())?;
        writeln!(file, "With balance:    {}", with_balance)?;
        writeln!(file, "Grand total:     ${:.2}", grand_total_usd)?;

        eprintln!();
        eprintln!("Results saved to {}", args.output);
        eprintln!(
            "Total: {} | With balance: {} | Grand total: ${:.2}",
            results.len(), with_balance, grand_total_usd
        );
    }

    eprintln!("Completed in {:.2?}", start.elapsed());
    Ok(())
}
