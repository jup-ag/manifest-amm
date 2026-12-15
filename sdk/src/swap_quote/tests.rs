use super::*;
use crate::{
    constants::{GLOBAL_BLOCK_SIZE, MARKET_BLOCK_SIZE, NO_EXPIRATION_LAST_VALID_SLOT},
    state::{ClaimedSeat, GlobalDeposit, GlobalTrader, OrderType},
};
use bytemuck::bytes_of;
use hypertree::{
    HyperTreeReadOperations, HyperTreeWriteOperations, NIL, RedBlackTree, get_mut_helper,
};
use solana_pubkey::Pubkey;

struct Order {
    maker: usize,
    /// Quote atoms per base atom as mantissa * 10^exponent.
    price: (u32, i8),
    base_atoms: u64,
    order_type: OrderType,
    last_valid_slot: u32,
}

fn order(maker: usize, price: (u32, i8), base_atoms: u64, order_type: OrderType) -> Order {
    Order {
        maker,
        price,
        base_atoms,
        order_type,
        last_valid_slot: NO_EXPIRATION_LAST_VALID_SLOT,
    }
}

fn limit(maker: usize, price: (u32, i8), base_atoms: u64) -> Order {
    order(maker, price, base_atoms, OrderType::Limit)
}

fn global(maker: usize, price: (u32, i8), base_atoms: u64) -> Order {
    order(maker, price, base_atoms, OrderType::Global)
}

/// Market account data whose seats are `makers` and whose `is_bid` side holds `orders`.
fn market_data(makers: &[Pubkey], is_bid: bool, orders: &[Order]) -> Vec<u8> {
    let mut dynamic: Vec<u8> = vec![0; (makers.len() + orders.len()) * MARKET_BLOCK_SIZE];
    let block = |i: usize| (i * MARKET_BLOCK_SIZE) as DataIndex;

    let mut seats: RedBlackTree<ClaimedSeat> = RedBlackTree::new(&mut dynamic, NIL, NIL);
    for (i, maker) in makers.iter().enumerate() {
        seats.insert(block(i), ClaimedSeat::new_empty(*maker));
    }
    let seats_root: DataIndex = seats.get_root_index();

    let mut book: RedBlackTree<RestingOrder> = RedBlackTree::new(&mut dynamic, NIL, NIL);
    for (i, order) in orders.iter().enumerate() {
        let price =
            QuoteAtomsPerBaseAtom::try_from_mantissa_and_exponent(order.price.0, order.price.1)
                .unwrap();
        let resting_order = RestingOrder::new(
            block(order.maker),
            BaseAtoms::new(order.base_atoms),
            price,
            i as u64,
            order.last_valid_slot,
            is_bid,
            order.order_type,
        )
        .unwrap();
        book.insert(block(makers.len() + i), resting_order);
    }
    let book_indices = (book.get_root_index(), book.get_max_index());

    let fixed = if is_bid {
        MarketFixed::new_for_test(seats_root, book_indices, (NIL, NIL))
    } else {
        MarketFixed::new_for_test(seats_root, (NIL, NIL), book_indices)
    };
    [bytes_of(&fixed), &dynamic].concat()
}

/// Global account data where each `(maker, balance)` has a seat and deposit.
fn global_data(deposits: &[(Pubkey, u64)]) -> Vec<u8> {
    let mut dynamic: Vec<u8> = vec![0; 2 * deposits.len() * GLOBAL_BLOCK_SIZE];
    let block = |i: usize| (i * GLOBAL_BLOCK_SIZE) as DataIndex;

    let mut deposit_tree: RedBlackTree<GlobalDeposit> = RedBlackTree::new(&mut dynamic, NIL, NIL);
    for (i, (maker, balance)) in deposits.iter().enumerate() {
        deposit_tree.insert(
            block(deposits.len() + i),
            GlobalDeposit::new_for_test(maker, GlobalAtoms::new(*balance)),
        );
    }
    let mut traders: RedBlackTree<GlobalTrader> = RedBlackTree::new(&mut dynamic, NIL, NIL);
    for (i, (maker, _)) in deposits.iter().enumerate() {
        traders.insert(
            block(i),
            GlobalTrader::new_empty(maker, block(deposits.len() + i)),
        );
    }
    let traders_root: DataIndex = traders.get_root_index();

    let mut bytes: Vec<u8> = vec![0; size_of::<GlobalFixed>()];
    let fixed: &mut GlobalFixed = get_mut_helper::<GlobalFixed>(&mut bytes, 0);
    *fixed = GlobalFixed::new_empty(&Pubkey::new_unique());
    fixed.set_global_traders_root_index_for_test(traders_root);
    bytes.extend_from_slice(&dynamic);
    bytes
}

fn fill(
    market: &[u8],
    is_base_in: bool,
    in_atoms: u64,
    global: Option<&[u8]>,
    transfer_blocked: bool,
    now_slot: u32,
) -> (u64, u64) {
    let global = global.map(|data| SwapGlobal::new(data, transfer_blocked).unwrap());
    let fill = market_ref(market)
        .unwrap()
        .swap_exact_in_fill(is_base_in, in_atoms, global, now_slot)
        .unwrap();
    (fill.base_atoms.as_u64(), fill.quote_atoms.as_u64())
}

/// Quote atoms out for `base_atoms` sold into `bids`.
fn sell_base(deposits: &[(Pubkey, u64)], bids: &[Order], base_atoms: u64) -> u64 {
    let makers: Vec<Pubkey> = deposits.iter().map(|(maker, _)| *maker).collect();
    let global = global_data(deposits);
    fill(
        &market_data(&makers, true, bids),
        true,
        base_atoms,
        Some(&global),
        false,
        0,
    )
    .1
}

#[test]
fn same_maker_global_orders_share_one_deposit() {
    // 100 @ 2 takes 200 of the 250 deposit, too little left for 100 @ 1.
    let maker = Pubkey::new_unique();
    let bids = [global(0, (2, 0), 100), global(0, (1, 0), 100)];
    assert_eq!(sell_base(&[(maker, 250)], &bids, 200), 200);
}

#[test]
fn different_makers_are_backed_independently() {
    let deposits = [(Pubkey::new_unique(), 250), (Pubkey::new_unique(), 250)];
    let bids = [global(0, (2, 0), 100), global(1, (1, 0), 100)];
    assert_eq!(sell_base(&deposits, &bids, 200), 300);
}

#[test]
fn partial_last_fill_only_needs_what_it_takes() {
    let maker = Pubkey::new_unique();
    let bids = [global(0, (2, 0), 100), global(0, (1, 0), 100)];
    assert_eq!(sell_base(&[(maker, 250)], &bids, 150), 250);
}

#[test]
fn a_maker_without_a_global_seat_is_unbacked_even_for_zero_atoms() {
    // A partial fill at 1e-12 needs zero global atoms, but a maker without a global seat is
    // still dropped, so the walk moves on to maker 1 (2 in full rounds up to 1 quote atom).
    let makers = [Pubkey::new_unique(), Pubkey::new_unique()];
    let bids = [
        global(0, (1, -12), 5),
        limit(1, (1, -12), 2),
        limit(1, (1, -12), 10),
    ];
    let market = market_data(&makers, true, &bids);
    let global = global_data(&[(makers[1], 0)]);
    assert_eq!(fill(&market, true, 3, Some(&global), false, 0), (3, 1));
    // With a seat, even an empty one, the zero-atom partial fill is backed and ends the walk.
    let global = global_data(&[(makers[0], 0)]);
    assert_eq!(fill(&market, true, 3, Some(&global), false, 0), (3, 0));
}

#[test]
fn a_missing_global_stops_the_walk_at_the_first_global_order() {
    let makers = [Pubkey::new_unique()];
    let bids = [
        limit(0, (3, 0), 10),
        global(0, (2, 0), 10),
        limit(0, (1, 0), 10),
    ];
    let market = market_data(&makers, true, &bids);
    assert_eq!(fill(&market, true, 30, None, false, 0), (10, 30));
}

#[test]
fn a_blocked_mint_drops_global_orders_and_keeps_walking() {
    let maker = Pubkey::new_unique();
    let bids = [
        limit(0, (3, 0), 10),
        global(0, (2, 0), 10),
        limit(0, (1, 0), 10),
    ];
    let market = market_data(&[maker], true, &bids);
    let global = global_data(&[(maker, 1_000)]);
    assert_eq!(fill(&market, true, 30, Some(&global), true, 0), (20, 40));
    assert_eq!(fill(&market, true, 30, Some(&global), false, 0), (30, 60));
}

#[test]
fn expired_orders_are_skipped() {
    let maker = Pubkey::new_unique();
    let mut expired = limit(0, (3, 0), 10);
    expired.last_valid_slot = 99;
    let bids = [expired, limit(0, (2, 0), 10)];
    let market = market_data(&[maker], true, &bids);
    assert_eq!(fill(&market, true, 10, None, false, 99), (10, 30));
    assert_eq!(fill(&market, true, 10, None, false, 100), (10, 20));
}

#[test]
fn quote_in_spends_the_live_budget_level_by_level() {
    // 9 quote buys 3 @ 1.5 for 4 (full fills round for the taker), then floor(5 / 2) = 2 @ 2.
    let maker = Pubkey::new_unique();
    let asks = [limit(0, (15, -1), 3), limit(0, (2, 0), 10)];
    let market = market_data(&[maker], false, &asks);
    assert_eq!(fill(&market, false, 9, None, false, 0), (5, 8));
    assert_eq!(fill(&market, false, 1, None, false, 0), (0, 0));
}

#[test]
fn quote_in_charges_global_asks_in_base() {
    // A 150 base deposit backs 100 @ 1 but not the next 100 @ 2.
    let maker = Pubkey::new_unique();
    let asks = [global(0, (1, 0), 100), global(0, (2, 0), 100)];
    let market = market_data(&[maker], false, &asks);
    let global = global_data(&[(maker, 150)]);
    assert_eq!(
        fill(&market, false, 1_000, Some(&global), false, 0),
        (100, 100)
    );
}

#[test]
fn an_exhausted_book_fills_what_it_holds() {
    let maker = Pubkey::new_unique();
    let bids = [limit(0, (2, 0), 10)];
    let market = market_data(&[maker], true, &bids);
    assert_eq!(fill(&market, true, 1_000, None, false, 0), (10, 20));
}

#[test]
fn market_and_global_data_are_checked() {
    assert!(market_ref(&[0; 8]).is_err());
    assert!(market_ref(&[0; size_of::<MarketFixed>()]).is_err());
    assert!(SwapGlobal::new(&[0; size_of::<GlobalFixed>()], false).is_err());
}

mod mint {
    use super::super::MintTransferRules;
    use spl_token_2022_interface::{
        extension::{
            BaseStateWithExtensionsMut, ExtensionType, PodStateWithExtensionsMut,
            transfer_fee::TransferFeeConfig, transfer_hook::TransferHook,
        },
        pod::PodMint,
    };

    fn mint(fee: Option<[(u64, u64, u16); 2]>, hook_program: Option<[u8; 32]>) -> Vec<u8> {
        let mut extensions = vec![];
        if fee.is_some() {
            extensions.push(ExtensionType::TransferFeeConfig);
        }
        if hook_program.is_some() {
            extensions.push(ExtensionType::TransferHook);
        }
        let len =
            ExtensionType::try_calculate_account_len::<spl_token_2022_interface::state::Mint>(
                &extensions,
            )
            .unwrap();
        let mut data = vec![0; len];
        let mut state =
            PodStateWithExtensionsMut::<PodMint>::unpack_uninitialized(&mut data).unwrap();
        state.base.is_initialized = true.into();
        if let Some([older, newer]) = fee {
            let config = state.init_extension::<TransferFeeConfig>(true).unwrap();
            for (fee, (epoch, maximum_fee, basis_points)) in [
                (&mut config.older_transfer_fee, older),
                (&mut config.newer_transfer_fee, newer),
            ] {
                fee.epoch = epoch.into();
                fee.maximum_fee = maximum_fee.into();
                fee.transfer_fee_basis_points = basis_points.into();
            }
        }
        if let Some(program_id) = hook_program {
            let hook = state.init_extension::<TransferHook>(true).unwrap();
            // An all-zero key is how the extension stores "no program".
            if program_id != [0; 32] {
                hook.program_id = Some(program_id.into()).try_into().unwrap();
            }
        }
        state.init_account_type().unwrap();
        data
    }

    fn rules(data: &[u8], epoch: u64) -> MintTransferRules {
        MintTransferRules::from_token_2022_mint(data, epoch).unwrap()
    }

    #[test]
    fn a_mint_without_extensions_charges_nothing() {
        for data in [vec![0; 82], mint(None, None)] {
            let rules = rules(&data, 0);
            assert_eq!(rules, MintTransferRules::default());
            assert_eq!(rules.post_fee_amount(1_000), 1_000);
            assert!(!rules.blocks_global_fills());
        }
    }

    #[test]
    fn the_fee_matches_spl_for_the_epoch_in_force() {
        let data = mint(Some([(0, 50, 100), (10, 1_000_000, 250)]), None);
        let config = spl_token_2022_interface::extension::StateWithExtensions::<
            spl_token_2022_interface::state::Mint,
        >::unpack(&data)
        .unwrap();
        let config = spl_token_2022_interface::extension::BaseStateWithExtensions::get_extension::<
            TransferFeeConfig,
        >(&config)
        .unwrap();
        for epoch in [0, 9, 10, 11] {
            let rules = rules(&data, epoch);
            assert!(rules.blocks_global_fills());
            for amount in [0, 1, 39, 40, 41, 1_999, 2_000, 10_000, 1 << 40, u64::MAX] {
                assert_eq!(
                    Some(rules.post_fee_amount(amount)),
                    config
                        .get_epoch_fee(epoch)
                        .calculate_post_fee_amount(amount),
                    "epoch {epoch} amount {amount}"
                );
            }
        }
    }

    #[test]
    fn a_zero_fee_in_force_does_not_block_global_fills() {
        let data = mint(Some([(0, 0, 100), (5, 0, 0)]), None);
        assert!(rules(&data, 4).blocks_global_fills());
        assert!(!rules(&data, 5).blocks_global_fills());
        assert_eq!(rules(&data, 5).post_fee_amount(1_000), 1_000);
    }

    #[test]
    fn only_a_set_hook_program_blocks_global_fills() {
        assert!(!rules(&mint(None, Some([0; 32])), 0).blocks_global_fills());
        assert!(rules(&mint(None, Some([7; 32])), 0).blocks_global_fills());
    }

    #[test]
    fn a_malformed_mint_is_rejected() {
        assert!(MintTransferRules::from_token_2022_mint(&[0; 100], 0).is_err());
        let mut data = mint(Some([(0, 0, 0), (0, 0, 0)]), None);
        data.truncate(data.len() - 4);
        assert!(MintTransferRules::from_token_2022_mint(&data, 0).is_err());
    }
}

mod malformed {
    use super::*;

    fn book() -> (Vec<u8>, Vec<u8>) {
        let makers = [Pubkey::new_unique(), Pubkey::new_unique()];
        let bids = [
            limit(0, (3, 0), 10),
            global(1, (25, -1), 10),
            global(0, (2, 0), 10),
            limit(1, (15, -1), 10),
            limit(0, (1, 0), 10),
        ];
        (
            market_data(&makers, true, &bids),
            global_data(&[(makers[0], 15), (makers[1], 1_000)]),
        )
    }

    fn quote(market: &[u8], global: &[u8]) -> Result<SwapFill, ProgramError> {
        quote_amount(market, global, 50)
    }

    fn quote_amount(market: &[u8], global: &[u8], in_atoms: u64) -> Result<SwapFill, ProgramError> {
        let global = SwapGlobal::new(global, false)?;
        market_ref(market)?.swap_exact_in_fill(true, in_atoms, Some(global), 0)
    }

    struct XorShift(u64);

    impl XorShift {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    #[test]
    fn truncated_accounts_fail_without_panicking() {
        let (market, global) = book();
        // 30 + 25 + 15 + 10: maker 0's global order needs 20 of its 15 deposit.
        assert_eq!(quote(&market, &global).unwrap().quote_atoms.as_u64(), 80);
        for len in 0..market.len() {
            let _ = quote(&market[..len], &global);
        }
        for len in 0..global.len() {
            let _ = quote(&market, &global[..len]);
        }
    }

    #[test]
    fn corrupt_links_and_values_fail_without_panicking_or_looping() {
        let (market, global) = book();
        let mut rng = XorShift(0x9e37_79b9_7f4a_7c15);
        for _ in 0..20_000 {
            let (mut market, mut global) = (market.clone(), global.clone());
            for _ in 0..1 + rng.next() % 4 {
                let target: &mut Vec<u8> = if rng.next().is_multiple_of(4) {
                    &mut global
                } else {
                    &mut market
                };
                let at = rng.next() as usize % target.len();
                // Small values point links at other nodes, which is how a cycle forms.
                target[at] = if rng.next().is_multiple_of(2) {
                    rng.next() as u8
                } else {
                    (rng.next() % 6 * 16) as u8
                };
            }
            let _ = quote(&market, &global);
        }
    }

    /// The book with two free blocks appended, the head pointing at `head` blocks past the first.
    fn book_with_free_list(head: usize) -> Vec<u8> {
        let (mut market, _) = book();
        let dynamic_len = market.len() - size_of::<MarketFixed>();
        let first = dynamic_len as DataIndex;
        let second = first + MARKET_BLOCK_SIZE as DataIndex;
        market.resize(market.len() + 2 * MARKET_BLOCK_SIZE, 0);
        let first_at = size_of::<MarketFixed>() + dynamic_len;
        market[first_at..first_at + 4].copy_from_slice(&second.to_le_bytes());
        let second_at = first_at + MARKET_BLOCK_SIZE;
        market[second_at..second_at + 4].copy_from_slice(&NIL.to_le_bytes());
        get_mut_helper::<MarketFixed>(&mut market, 0)
            .set_free_list_head_for_test(first + (head * MARKET_BLOCK_SIZE) as DataIndex);
        market
    }

    #[test]
    fn free_blocks_are_counted_without_panicking_on_a_truncated_free_list() {
        let two_free = book_with_free_list(0);
        assert_eq!(
            market_ref(&two_free).unwrap().checked_has_two_free_blocks(),
            Ok(true)
        );
        let one_free = book_with_free_list(1);
        assert_eq!(
            market_ref(&one_free).unwrap().checked_has_two_free_blocks(),
            Ok(false)
        );
        for len in size_of::<MarketFixed>()..two_free.len() {
            let truncated = market_ref(&two_free[..len]).unwrap();
            // The head is the second-to-last block and reads only once all of it is there.
            let head_fits = len >= two_free.len() - MARKET_BLOCK_SIZE;
            assert_eq!(
                truncated.checked_has_two_free_blocks().is_ok(),
                head_fits,
                "len {len}"
            );
        }
    }

    #[test]
    fn a_cycle_runs_out_of_reads() {
        let (mut market, global) = book();
        let fixed_len = size_of::<MarketFixed>();
        // Each order node's left link points at itself.
        let mut index = fixed_len + 2 * MARKET_BLOCK_SIZE;
        while index < market.len() {
            let own = ((index - fixed_len) as u32).to_le_bytes();
            market[index..index + 4].copy_from_slice(&own);
            index += MARKET_BLOCK_SIZE;
        }
        // A taker that never runs out keeps revisiting the best order until the reads run out.
        assert_eq!(
            quote_amount(&market, &global, u64::MAX / 2),
            Err(ProgramError::InvalidAccountData)
        );
    }
}

#[test]
fn a_walk_through_a_whole_large_book_stays_within_the_read_budget() {
    // The budget is a quarter read per byte; a full walk costs about 8 reads per 80-byte order.
    let maker = Pubkey::new_unique();
    let orders: Vec<Order> = (1..=2_000).map(|price| limit(0, (price, 0), 1)).collect();
    for is_bid in [true, false] {
        let market = market_data(&[maker], is_bid, &orders);
        let in_atoms = if is_bid { 10_000 } else { u64::MAX / 2 };
        let (base, _) = fill(&market, is_bid, in_atoms, None, false, 0);
        assert_eq!(base, 2_000);
    }
}
