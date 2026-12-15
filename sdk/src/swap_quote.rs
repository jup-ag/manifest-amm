//! Exact-in quote of the program's `swap` over borrowed account data, read in place. It replays
//! the taker walk of Bonasa-Tech/manifest c4082019, the build verified on mainnet.

use bytemuck::Pod;
use hypertree::{DataIndex, NIL, RBTREE_OVERHEAD_BYTES};
use solana_program_error::ProgramError;
use solana_pubkey::Pubkey;

use crate::{
    quantities::{BaseAtoms, GlobalAtoms, QuoteAtoms, QuoteAtomsPerBaseAtom, WrapperU64},
    state::{
        ClaimedSeat, DynamicAccount, GlobalDeposit, GlobalFixed, GlobalTrader, MarketFixed,
        MarketRef, RestingOrder,
    },
    validation::ManifestAccount,
};

/// The global account of the mint the taker receives, as the swap passes it.
#[derive(Clone, Copy)]
pub struct SwapGlobal<'a> {
    fixed: &'a GlobalFixed,
    dynamic: &'a [u8],
    /// A transfer fee or hook on the mint makes the program drop every global order.
    transfer_blocked: bool,
}

impl<'a> SwapGlobal<'a> {
    pub fn new(data: &'a [u8], transfer_blocked: bool) -> Result<Self, ProgramError> {
        let (fixed, dynamic) = split_fixed::<GlobalFixed>(data)?;
        Ok(Self {
            fixed,
            dynamic,
            transfer_blocked,
        })
    }

    /// The trader's global balance, `None` without a global seat (never claimed, or evicted).
    fn deposit_atoms(&self, trader: &Pubkey) -> Result<Option<GlobalAtoms>, ProgramError> {
        let mut nodes = Nodes::new(self.dynamic);
        let mut index: DataIndex = self.fixed.get_global_traders_root_index();
        while index != NIL {
            let global_trader: &GlobalTrader = nodes.value(index)?;
            index = match global_trader.get_trader().cmp(trader) {
                std::cmp::Ordering::Greater => nodes.link(index, LEFT)?,
                std::cmp::Ordering::Less => nodes.link(index, RIGHT)?,
                std::cmp::Ordering::Equal => {
                    let deposit: &GlobalDeposit = nodes.value(global_trader.get_deposit_index())?;
                    return Ok(Some(deposit.get_balance_atoms()));
                }
            };
        }
        Ok(None)
    }
}

/// What a swap fills, before any transfer fee.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SwapFill {
    pub base_atoms: BaseAtoms,
    pub quote_atoms: QuoteAtoms,
}

impl SwapFill {
    /// What leaves the market vault for the taker.
    pub fn out_atoms(&self, is_base_in: bool) -> u64 {
        if is_base_in {
            self.quote_atoms.as_u64()
        } else {
            self.base_atoms.as_u64()
        }
    }
}

/// The market in `data`, a market account's data.
pub fn market_ref(data: &[u8]) -> Result<MarketRef<'_>, ProgramError> {
    let (fixed, dynamic) = split_fixed::<MarketFixed>(data)?;
    Ok(MarketRef { fixed, dynamic })
}

fn split_fixed<T: Pod + ManifestAccount>(data: &[u8]) -> Result<(&T, &[u8]), ProgramError> {
    let (fixed, dynamic) = data
        .split_at_checked(size_of::<T>())
        .ok_or(ProgramError::InvalidAccountData)?;
    let fixed: &T =
        bytemuck::try_from_bytes(fixed).map_err(|_| ProgramError::InvalidAccountData)?;
    fixed.verify_discriminant()?;
    Ok((fixed, dynamic))
}

const LEFT: usize = 0;
const RIGHT: usize = 4;
const PARENT: usize = 8;

/// Bounds-checked reads of hypertree nodes, so malformed account data fails the quote rather than
/// panicking, and a cycle in its links runs out of reads rather than looping forever.
struct Nodes<'a> {
    data: &'a [u8],
    reads_left: usize,
}

impl<'a> Nodes<'a> {
    fn new(data: &'a [u8]) -> Self {
        // A full in-order walk reads each node's links a few times; a node is at least 16 bytes.
        Self {
            data,
            reads_left: data.len() / 4 + 16,
        }
    }

    fn bytes(
        &mut self,
        index: DataIndex,
        offset: usize,
        len: usize,
    ) -> Result<&'a [u8], ProgramError> {
        self.reads_left = self
            .reads_left
            .checked_sub(1)
            .ok_or(ProgramError::InvalidAccountData)?;
        let start = (index as usize)
            .checked_add(offset)
            .ok_or(ProgramError::InvalidAccountData)?;
        start
            .checked_add(len)
            .and_then(|end| self.data.get(start..end))
            .ok_or(ProgramError::InvalidAccountData)
    }

    fn link(&mut self, index: DataIndex, field: usize) -> Result<DataIndex, ProgramError> {
        let bytes = self.bytes(index, field, size_of::<DataIndex>())?;
        let mut link = [0; size_of::<DataIndex>()];
        link.copy_from_slice(bytes);
        Ok(DataIndex::from_le_bytes(link))
    }

    fn value<T: Pod>(&mut self, index: DataIndex) -> Result<&'a T, ProgramError> {
        let bytes = self.bytes(index, RBTREE_OVERHEAD_BYTES, size_of::<T>())?;
        bytemuck::try_from_bytes(bytes).map_err(|_| ProgramError::InvalidAccountData)
    }

    /// `RedBlackTreeReadOnly::get_next_lower_index`: the next order in a bookside walk.
    fn next_lower(&mut self, index: DataIndex, root: DataIndex) -> Result<DataIndex, ProgramError> {
        let left = self.link(index, LEFT)?;
        if left != NIL {
            let mut current = left;
            loop {
                let right = self.link(current, RIGHT)?;
                if right == NIL {
                    return Ok(current);
                }
                current = right;
            }
        }
        let mut current = index;
        let mut parent = self.link(index, PARENT)?;
        while current != root {
            if self.link(parent, LEFT)? != current {
                break;
            }
            current = parent;
            parent = self.link(parent, PARENT)?;
        }
        Ok(if current == root { NIL } else { parent })
    }
}

/// Global atoms taken from each maker's deposit so far, as the program reduces it fill by fill.
#[derive(Default)]
struct GlobalAtomsUsed(Vec<(DataIndex, GlobalAtoms)>);

impl GlobalAtomsUsed {
    fn get(&self, maker_index: DataIndex) -> GlobalAtoms {
        self.0
            .iter()
            .find(|(index, _)| *index == maker_index)
            .map_or(GlobalAtoms::ZERO, |(_, atoms)| *atoms)
    }

    fn set(&mut self, maker_index: DataIndex, atoms: GlobalAtoms) {
        match self.0.iter_mut().find(|(index, _)| *index == maker_index) {
            Some((_, used)) => *used = atoms,
            None => self.0.push((maker_index, atoms)),
        }
    }
}

impl<'a> DynamicAccount<&'a MarketFixed, &'a [u8]> {
    /// `in_atoms` is what reaches the vault after any transfer fee; `output_global` is `None`
    /// when the swap's global account does not exist.
    pub fn swap_exact_in_fill(
        &self,
        is_base_in: bool,
        in_atoms: u64,
        output_global: Option<SwapGlobal>,
        now_slot: u32,
    ) -> Result<SwapFill, ProgramError> {
        // The taker bids when it brings quote, and then matches the asks.
        let is_bid: bool = !is_base_in;
        let (root_index, mut maker_order_index) = if is_bid {
            (
                self.fixed.get_asks_root_index(),
                self.fixed.get_asks_best_index(),
            )
        } else {
            (
                self.fixed.get_bids_root_index(),
                self.fixed.get_bids_best_index(),
            )
        };
        let mut nodes = Nodes::new(self.dynamic);
        let (mut remaining_base_atoms, mut remaining_quote_atoms) = if is_bid {
            (BaseAtoms::ZERO, Some(QuoteAtoms::new(in_atoms)))
        } else {
            (BaseAtoms::new(in_atoms), None)
        };

        let mut global_atoms_used = GlobalAtomsUsed::default();
        let mut fill = SwapFill::default();
        while maker_order_index != NIL {
            let maker_order: &RestingOrder = nodes.value(maker_order_index)?;
            maker_order_index = nodes.next_lower(maker_order_index, root_index)?;

            let taker_exhausted = match remaining_quote_atoms {
                Some(quote_atoms) => quote_atoms == QuoteAtoms::ZERO,
                None => remaining_base_atoms == BaseAtoms::ZERO,
            };
            if taker_exhausted {
                break;
            }
            if maker_order.is_expired(now_slot) || maker_order.get_num_base_atoms().as_u64() == 0 {
                continue;
            }

            let matched_price: QuoteAtomsPerBaseAtom = maker_order.get_price();
            let base_atoms_limit: BaseAtoms = match remaining_quote_atoms {
                Some(quote_atoms) => {
                    let affordable: BaseAtoms = matched_price
                        .checked_base_for_quote(quote_atoms, false)
                        .unwrap_or(BaseAtoms::new(u64::MAX));
                    if affordable == BaseAtoms::ZERO {
                        break;
                    }
                    affordable
                }
                None => remaining_base_atoms,
            };
            let did_fully_match_resting_order: bool =
                base_atoms_limit >= maker_order.get_num_base_atoms();
            let base_atoms_traded: BaseAtoms =
                base_atoms_limit.min(maker_order.get_num_base_atoms());
            // Full fills round in the taker's favor, partial fills in the maker's.
            let quote_atoms_traded: QuoteAtoms = matched_price.checked_quote_for_base(
                base_atoms_traded,
                is_bid != did_fully_match_resting_order,
            )?;

            if maker_order.is_global() {
                let Some(global) = output_global.as_ref() else {
                    break;
                };
                // A taker bringing quote takes base from the maker's global, and vice versa.
                let global_atoms_needed = GlobalAtoms::new(if is_bid {
                    base_atoms_traded.as_u64()
                } else {
                    quote_atoms_traded.as_u64()
                });
                let maker_index: DataIndex = maker_order.get_trader_index();
                let maker: &ClaimedSeat = nodes.value(maker_index)?;
                let Some(deposit_atoms) = global.deposit_atoms(&maker.trader)? else {
                    continue;
                };
                let used: GlobalAtoms = global_atoms_used.get(maker_index);
                let available: GlobalAtoms = deposit_atoms.checked_sub(used)?;
                if global_atoms_needed > available || global.transfer_blocked {
                    continue;
                }
                global_atoms_used.set(maker_index, used.checked_add(global_atoms_needed)?);
            }

            if let Some(quote_atoms) = &mut remaining_quote_atoms {
                *quote_atoms = quote_atoms.checked_sub(quote_atoms_traded)?;
            }
            fill.base_atoms = fill.base_atoms.checked_add(base_atoms_traded)?;
            fill.quote_atoms = fill.quote_atoms.checked_add(quote_atoms_traded)?;

            if !did_fully_match_resting_order {
                break;
            }
            if remaining_quote_atoms.is_none() {
                remaining_base_atoms = remaining_base_atoms.checked_sub(base_atoms_traded)?;
            }
        }
        Ok(fill)
    }
}

const MINT_LEN: usize = 82;
const ACCOUNT_LEN: usize = 165;
const ACCOUNT_TYPE_MINT: u8 = 1;
const EXTENSION_TRANSFER_FEE_CONFIG: u16 = 1;
const EXTENSION_TRANSFER_HOOK: u16 = 14;
const ONE_IN_BASIS_POINTS: u128 = 10_000;

/// The transfer fee in force for one epoch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EpochTransferFee {
    pub maximum_fee: u64,
    pub basis_points: u16,
}

impl EpochTransferFee {
    /// `spl_token_2022::extension::transfer_fee::TransferFee::calculate_fee`.
    fn fee(&self, amount: u64) -> Option<u64> {
        if self.basis_points == 0 || amount == 0 {
            return Some(0);
        }
        let raw_fee: u64 = (amount as u128)
            .checked_mul(u128::from(self.basis_points))?
            .div_ceil(ONE_IN_BASIS_POINTS)
            .try_into()
            .ok()?;
        Some(raw_fee.min(self.maximum_fee))
    }
}

/// The transfer fee in force and whether a hook program is set; an SPL Token mint has neither.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MintTransferRules {
    pub transfer_fee: Option<EpochTransferFee>,
    pub has_transfer_hook_program: bool,
}

impl MintTransferRules {
    /// Reads a Token-2022 mint's data as the program does at `epoch`.
    pub fn from_token_2022_mint(data: &[u8], epoch: u64) -> Result<Self, ProgramError> {
        let mut rules = Self::default();
        if data.len() == MINT_LEN {
            return Ok(rules);
        }
        if data.get(ACCOUNT_LEN) != Some(&ACCOUNT_TYPE_MINT) {
            return Err(ProgramError::InvalidAccountData);
        }
        let mut extensions: &[u8] = data.get(ACCOUNT_LEN + 1..).unwrap_or_default();
        while let [type_0, type_1, length_0, length_1, rest @ ..] = extensions {
            let extension_type = u16::from_le_bytes([*type_0, *type_1]);
            if extension_type == 0 {
                break;
            }
            let length = usize::from(u16::from_le_bytes([*length_0, *length_1]));
            let value: &[u8] = rest.get(..length).ok_or(ProgramError::InvalidAccountData)?;
            match extension_type {
                EXTENSION_TRANSFER_FEE_CONFIG => {
                    // Two authorities and the withheld amount precede the older and newer fees.
                    let fee_at = |offset: usize| -> Option<(u64, EpochTransferFee)> {
                        let fee = value.get(offset..offset + 18)?;
                        Some((
                            u64::from_le_bytes(fee[0..8].try_into().ok()?),
                            EpochTransferFee {
                                maximum_fee: u64::from_le_bytes(fee[8..16].try_into().ok()?),
                                basis_points: u16::from_le_bytes(fee[16..18].try_into().ok()?),
                            },
                        ))
                    };
                    let (_, older) = fee_at(72).ok_or(ProgramError::InvalidAccountData)?;
                    let (newer_epoch, newer) =
                        fee_at(90).ok_or(ProgramError::InvalidAccountData)?;
                    rules.transfer_fee = Some(if epoch >= newer_epoch { newer } else { older });
                }
                EXTENSION_TRANSFER_HOOK => {
                    let program_id = value.get(32..64).ok_or(ProgramError::InvalidAccountData)?;
                    rules.has_transfer_hook_program = program_id.iter().any(|byte| *byte != 0);
                }
                _ => {}
            }
            extensions = rest.get(length..).unwrap_or_default();
        }
        Ok(rules)
    }

    /// What arrives after the transfer fee, as the swap computes it.
    pub fn post_fee_amount(&self, amount: u64) -> u64 {
        self.transfer_fee
            .and_then(|fee| amount.checked_sub(fee.fee(amount)?))
            .unwrap_or(amount)
    }

    /// The program drops global orders on a mint it cannot move out of a global.
    pub fn blocks_global_fills(&self) -> bool {
        self.has_transfer_hook_program
            || self
                .transfer_fee
                .is_some_and(|transfer_fee| transfer_fee.basis_points != 0)
    }
}

#[cfg(test)]
mod tests;
