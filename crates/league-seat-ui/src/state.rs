use alloc::borrow::ToOwned;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use league_seat_types::{
    AssetId, AtomicSwapProposal, BondProposal, BondSettlementMode, CharterBidOrder, CharterRole,
    CheckProposal, CommitmentHash, ContractDeliveryOrder, ConverterRunOrder, CouncilPlatform,
    CouncilVoteBallot, DualEscrowProposal, EscrowFinishUnlock, EscrowProposal, HARD_TURN_CAP,
    IntentHeader, IntentPledge, IntentTarget, LedgerProofView, MarketAction, OfferProposal,
    OfferSide, PreimageSecret, PreviewTieMode, ProjectDeliveryOrder, SealedOrderBundle, Seat,
    SeatIntent, SeatKeyCode, SeatKeyEvent, SeatObservation, SeatScreenView, SwapLeg,
    TurnClockDisplay, Units, WhatIfPreview, WhisperDeskStatus, WhisperInboxSnapshot,
};

/// Pass label rendered inside the Curtain hand-off screen and header banner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PassKind {
    /// Phase-1 Sub-Pass A before cancel lock engages.
    #[default]
    SubPassA,
    /// Phase-1 Sub-Pass B and Phase-2 bundle staging after cancel lock engages.
    SubPassB,
}

impl PassKind {
    /// Human-readable label for this sub-pass.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::SubPassA => "Sub-Pass A (Open Market & Talk)",
            Self::SubPassB => "Sub-Pass B (Post-Lock & Sealed Commit)",
        }
    }
}

/// Active tab inside the Center Action & Order Composer zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CenterTab {
    /// Tab 1: Phase-1 `MarketAction` composer.
    #[default]
    MarketAndContracts,
    /// Tab 2: Phase-2 `SealedOrderBundle` composer (Turn-4n vote & Turn-6n charter bids).
    WorkshopDealsPolitics,
    /// Tab 3: Human What-If Sandbox (`preview_what_if`).
    WhatIfSandbox,
    /// Tab 4: Off-ledger Diplomatic Desk typed whisper composer & untrusted inbox.
    DiplomaticDesk,
}

impl CenterTab {
    /// Zero-based index inside the center tab strip (`0..=3`).
    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            Self::MarketAndContracts => 0,
            Self::WorkshopDealsPolitics => 1,
            Self::WhatIfSandbox => 2,
            Self::DiplomaticDesk => 3,
        }
    }

    /// Steps forward (`forward = true`) or backward (`forward = false`) across enabled tabs.
    #[must_use]
    pub const fn cycle(self, forward: bool) -> Self {
        match (self, forward) {
            (Self::MarketAndContracts, true) => Self::WorkshopDealsPolitics,
            (Self::WorkshopDealsPolitics, true) => Self::WhatIfSandbox,
            (Self::WhatIfSandbox, true) => Self::DiplomaticDesk,
            (Self::DiplomaticDesk, true) => Self::MarketAndContracts,
            (Self::MarketAndContracts, false) => Self::DiplomaticDesk,
            (Self::WorkshopDealsPolitics, false) => Self::MarketAndContracts,
            (Self::WhatIfSandbox, false) => Self::WorkshopDealsPolitics,
            (Self::DiplomaticDesk, false) => Self::WhatIfSandbox,
        }
    }
}

/// Focused scrollable zone when navigating with Up/Down/PageUp/PageDown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FocusZone {
    /// Left public table & ledger mirror pane.
    PublicLedger,
    /// Center composer/sandbox tab workspace.
    #[default]
    CenterTabs,
    /// Right seat diagnostics & private vault drawer.
    PrivateDrawer,
}

impl FocusZone {
    /// Cycles focus across the three scrollable turn zones.
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::PublicLedger => Self::CenterTabs,
            Self::CenterTabs => Self::PrivateDrawer,
            Self::PrivateDrawer => Self::PublicLedger,
        }
    }
}

/// Selectable `MarketAction` builder variant in Tab 1 (`Market & Contracts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MarketActionKind {
    /// `MarketAction::PostOffer`
    #[default]
    PostOffer,
    /// `MarketAction::CancelOffer` (blocked once `cancel_locked == true`)
    CancelOffer,
    /// `MarketAction::CreateCheck`
    CreateCheck,
    /// `MarketAction::CancelCheck`
    CancelCheck,
    /// `MarketAction::CreateEscrow`
    CreateEscrow,
    /// `MarketAction::CancelExpiredEscrow`
    CancelExpiredEscrow,
    /// `MarketAction::RecordIntentPledge`
    RecordIntentPledge,
    /// `MarketAction::StandForOffice`
    StandForOffice,
    /// `MarketAction::FlagWashFreeze`
    FlagWashFreeze,
    /// `MarketAction::TownImport`
    TownImport,
}

pub(crate) const ALL_MARKET_KINDS: [MarketActionKind; 10] = [
    MarketActionKind::PostOffer,
    MarketActionKind::CancelOffer,
    MarketActionKind::CreateCheck,
    MarketActionKind::CancelCheck,
    MarketActionKind::CreateEscrow,
    MarketActionKind::CancelExpiredEscrow,
    MarketActionKind::RecordIntentPledge,
    MarketActionKind::StandForOffice,
    MarketActionKind::FlagWashFreeze,
    MarketActionKind::TownImport,
];

impl MarketActionKind {
    /// Short human-readable title for this `MarketAction` variant.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::PostOffer => "PostOffer",
            Self::CancelOffer => "CancelOffer",
            Self::CreateCheck => "CreateCheck",
            Self::CancelCheck => "CancelCheck",
            Self::CreateEscrow => "CreateEscrow",
            Self::CancelExpiredEscrow => "CancelExpiredEscrow",
            Self::RecordIntentPledge => "RecordIntentPledge",
            Self::StandForOffice => "StandForOffice",
            Self::FlagWashFreeze => "FlagWashFreeze",
            Self::TownImport => "TownImport",
        }
    }
}

/// Selectable section inside Tab 2 (`Workshop, Deals & Politics`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BundleSection {
    /// Tier-2 `converter_runs`
    #[default]
    ConverterRuns,
    /// Tier-3 `project_deliveries`
    ProjectDeliveries,
    /// Bilateral `atomic_swaps`
    AtomicSwaps,
    /// Direct `contract_deliveries`
    ContractDeliveries,
    /// Co-signed `dual_escrows`
    DualEscrows,
    /// Voluntary `debt_repayment_cred`
    DebtRepayment,
    /// Conditional `escrow_finishes`
    EscrowFinishes,
    /// Track-2 `check_cashes`
    CheckCashes,
    /// Turn-`4n` `council_vote`
    CouncilVote,
    /// Turn-`6n` `charter_bids`
    CharterBids,
}

impl BundleSection {
    /// Short human-readable title for this `SealedOrderBundle` section.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ConverterRuns => "Converter Runs",
            Self::ProjectDeliveries => "Project Deliveries",
            Self::AtomicSwaps => "Atomic Swaps",
            Self::ContractDeliveries => "Contract Deliveries",
            Self::DualEscrows => "Dual Escrows",
            Self::DebtRepayment => "Debt Repayment",
            Self::EscrowFinishes => "Escrow Finishes",
            Self::CheckCashes => "Check Presentations",
            Self::CouncilVote => "Council Vote (Turn 4n)",
            Self::CharterBids => "Charter Bids (Turn 6n)",
        }
    }
}

pub(crate) fn visible_bundle_sections(turn: u8) -> Vec<BundleSection> {
    let mut out = alloc::vec![
        BundleSection::ConverterRuns,
        BundleSection::ProjectDeliveries,
        BundleSection::AtomicSwaps,
        BundleSection::ContractDeliveries,
        BundleSection::DualEscrows,
        BundleSection::DebtRepayment,
        BundleSection::EscrowFinishes,
        BundleSection::CheckCashes,
    ];
    if turn > 0 && turn.is_multiple_of(4) {
        out.push(BundleSection::CouncilVote);
    }
    if turn > 0 && turn.is_multiple_of(6) {
        out.push(BundleSection::CharterBids);
    }
    out
}

/// Selection indices preserved across a hot-seat hand-off (`docs/club-mode-design.md` §1.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SeatUiSelection {
    /// Currently focused zone.
    pub focus_zone: FocusZone,
    /// Selected index into `ALL_MARKET_KINDS`.
    pub market_kind_idx: usize,
    /// Selected editable parameter field for the active `MarketActionKind`.
    pub market_field_idx: usize,
    /// Selected index into `visible_bundle_sections(obs.turn)`.
    pub bundle_section_idx: usize,
    /// Selected editable parameter field for the active `BundleSection`.
    pub bundle_field_idx: usize,
    /// Selected toggle row inside the What-If Sandbox.
    pub what_if_row_idx: usize,
    /// Selected row index inside the Public Ledger zone.
    pub ledger_row_idx: usize,
    /// Selected row index inside the Private Drawer zone.
    pub drawer_row_idx: usize,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct MarketComposerFields {
    pub(crate) side_buy: bool,
    pub(crate) good_kind_raw: bool,
    pub(crate) check_asset_mode: u8,
    pub(crate) good_idx: u8,
    pub(crate) amount: Units,
    pub(crate) price_per_unit_cred: Units,
    pub(crate) domain_id: Option<u8>,
    pub(crate) is_hybrid: bool,
    pub(crate) target_id: u64,
    pub(crate) counterparty: u8,
    pub(crate) deliver_min: Units,
    pub(crate) due_turn: u8,
    pub(crate) expiration_turn: u8,
    pub(crate) finish_after_turn: Option<u8>,
    pub(crate) cancel_after_turn: u8,
    pub(crate) has_condition: bool,
    pub(crate) has_bond: bool,
    pub(crate) bond_buyer_dvp: bool,
    pub(crate) bond_required_units: Units,
    pub(crate) bond_deadline_turn: u8,
    pub(crate) pledge_target_kind: u8,
    pub(crate) honor_weight: Units,
    pub(crate) office_turn: u8,
    pub(crate) platform_raw_tariff_bps: u16,
    pub(crate) platform_refined_tariff_bps: u16,
    pub(crate) platform_admit_domain: Option<u8>,
    pub(crate) platform_revoke_domain: Option<u8>,
}

impl Default for MarketComposerFields {
    fn default() -> Self {
        Self {
            side_buy: true,
            good_kind_raw: true,
            check_asset_mode: 0,
            good_idx: 1,
            amount: 1_000,
            price_per_unit_cred: 1_200,
            domain_id: None,
            is_hybrid: false,
            target_id: 1,
            counterparty: 1,
            deliver_min: 800,
            due_turn: 0,
            expiration_turn: 0,
            finish_after_turn: None,
            cancel_after_turn: 0,
            has_condition: false,
            has_bond: false,
            bond_buyer_dvp: false,
            bond_required_units: 1_000,
            bond_deadline_turn: 0,
            pledge_target_kind: 0,
            honor_weight: 500,
            office_turn: 4,
            platform_raw_tariff_bps: 800,
            platform_refined_tariff_bps: 600,
            platform_admit_domain: None,
            platform_revoke_domain: None,
        }
    }
}

impl MarketComposerFields {
    pub(crate) fn selected_good(&self, seat_count: u8) -> AssetId {
        let g = self.good_idx % seat_count.max(1);
        if self.good_kind_raw {
            AssetId::Raw(g)
        } else {
            AssetId::Refined(g)
        }
    }

    pub(crate) fn selected_check_asset(&self, seat_count: u8) -> AssetId {
        let g = self.good_idx % seat_count.max(1);
        match self.check_asset_mode % 3 {
            0 => AssetId::Cred,
            1 => AssetId::Raw(g),
            _ => AssetId::Refined(g),
        }
    }

    pub(crate) fn build_action(
        &self,
        obs: &SeatObservation,
        kind: MarketActionKind,
    ) -> MarketAction {
        let seat = obs.seat;
        let n = obs.spec.seat_count.max(1);
        let peer = self.counterparty % n;
        let peer_other = if peer == seat && n > 1 {
            (seat + 1) % n
        } else {
            peer
        };
        let good = self.selected_good(n);
        let due = if self.due_turn == 0 {
            obs.turn.min(HARD_TURN_CAP)
        } else {
            self.due_turn.min(HARD_TURN_CAP)
        };
        let exp = if self.expiration_turn == 0 {
            due.saturating_add(3)
                .max(due.saturating_add(1))
                .min(HARD_TURN_CAP)
        } else {
            self.expiration_turn.min(HARD_TURN_CAP)
        };
        let cancel_after = if self.cancel_after_turn == 0 {
            obs.turn
                .saturating_add(4)
                .max(obs.turn.saturating_add(1))
                .min(HARD_TURN_CAP)
        } else {
            self.cancel_after_turn.min(HARD_TURN_CAP)
        };
        let bond_deadline = if self.bond_deadline_turn == 0 {
            obs.turn
                .saturating_add(2)
                .min(cancel_after.saturating_sub(1))
                .max(obs.turn)
                .min(HARD_TURN_CAP)
        } else {
            self.bond_deadline_turn.min(HARD_TURN_CAP)
        };
        let next_office_turn = ((obs.turn.saturating_add(3)) / 4)
            .saturating_mul(4)
            .clamp(4, HARD_TURN_CAP);
        let office_turn = if self.office_turn == 0 {
            next_office_turn
        } else {
            self.office_turn
        };

        match kind {
            MarketActionKind::PostOffer => MarketAction::PostOffer {
                seat,
                order: OfferProposal {
                    side: if self.side_buy {
                        OfferSide::Buy
                    } else {
                        OfferSide::Sell
                    },
                    good,
                    amount: self.amount.max(1),
                    price_per_unit_cred: self.price_per_unit_cred.max(1),
                    domain_id: self.domain_id,
                    is_hybrid: self.is_hybrid,
                },
            },
            MarketActionKind::CancelOffer => MarketAction::CancelOffer {
                seat,
                offer_id: self.target_id,
            },
            MarketActionKind::CreateCheck => MarketAction::CreateCheck {
                seat,
                check: CheckProposal {
                    payee: peer_other,
                    asset: self.selected_check_asset(n),
                    send_max: self.amount.max(1),
                    deliver_min: self.deliver_min.clamp(1, self.amount.max(1)),
                    due_turn: due,
                    expiration_turn: exp,
                },
            },
            MarketActionKind::CancelCheck => MarketAction::CancelCheck {
                seat,
                check_id: self.target_id,
            },
            MarketActionKind::CreateEscrow => MarketAction::CreateEscrow {
                seat,
                escrow: EscrowProposal {
                    destination: peer_other,
                    asset: AssetId::Cred,
                    amount: self.amount.max(1),
                    finish_after_turn: self.finish_after_turn,
                    cancel_after_turn: cancel_after,
                    condition_hash: if self.has_condition {
                        Some(CommitmentHash([0x5A; 32]))
                    } else {
                        None
                    },
                    bond: if self.has_bond {
                        Some(BondProposal {
                            good,
                            required_units: self.bond_required_units.max(1),
                            deadline_turn: bond_deadline,
                            mode: if self.bond_buyer_dvp {
                                BondSettlementMode::BuyerDvpPayment
                            } else {
                                BondSettlementMode::SellerPerformanceBond
                            },
                        })
                    } else {
                        None
                    },
                },
            },
            MarketActionKind::CancelExpiredEscrow => MarketAction::CancelExpiredEscrow {
                seat,
                escrow_id: self.target_id,
            },
            MarketActionKind::RecordIntentPledge => {
                let target = match self.pledge_target_kind % 3 {
                    0 => IntentTarget::VoteForSeat {
                        office_turn,
                        candidate: peer_other,
                    },
                    1 => IntentTarget::PreserveCartelMembership {
                        office_turn,
                        domain_id: self.domain_id.unwrap_or(0),
                        beneficiary: peer_other,
                    },
                    _ => IntentTarget::RevealPreimage {
                        escrow_id: self.target_id.max(1),
                        condition: CommitmentHash([0x5A; 32]),
                    },
                };
                MarketAction::RecordIntentPledge {
                    seat,
                    pledge: IntentPledge {
                        pledge_id: self.target_id.max(1),
                        promisor: seat,
                        counterparty: peer_other,
                        target,
                        honor_weight: self.honor_weight.max(1),
                        memo_digest: [0x22; 32],
                    },
                }
            }
            MarketActionKind::StandForOffice => MarketAction::StandForOffice {
                seat,
                platform: CouncilPlatform {
                    proposed_tariffs_bps: alloc::vec![(
                        seat,
                        (
                            self.platform_raw_tariff_bps.min(3_500),
                            self.platform_refined_tariff_bps.min(3_500)
                        )
                    )],
                    cartel_admissions: self
                        .platform_admit_domain
                        .map_or_else(Vec::new, |d| alloc::vec![(d, peer_other)]),
                    cartel_revocations: self
                        .platform_revoke_domain
                        .map_or_else(Vec::new, |d| alloc::vec![(d, peer_other)]),
                },
            },
            MarketActionKind::FlagWashFreeze => MarketAction::FlagWashFreeze {
                inspector: seat,
                target_seat: peer_other,
            },
            MarketActionKind::TownImport => MarketAction::TownImport {
                seat,
                good,
                amount: self.amount.max(1),
            },
        }
    }
}

impl fmt::Debug for MarketComposerFields {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MarketComposerFields(<redacted>)")
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct BundleComposerFields {
    pub(crate) recipe_idx: usize,
    pub(crate) runs: u32,
    pub(crate) project_id: u16,
    pub(crate) batches: u32,
    pub(crate) swap_id: u64,
    pub(crate) swap_taker: u8,
    pub(crate) swap_maker_raw: bool,
    pub(crate) swap_maker_good: u8,
    pub(crate) swap_maker_amount: Units,
    pub(crate) swap_taker_raw: bool,
    pub(crate) swap_taker_good: u8,
    pub(crate) swap_taker_amount: Units,
    pub(crate) cd_counterparty: u8,
    pub(crate) cd_raw: bool,
    pub(crate) cd_good: u8,
    pub(crate) cd_amount: Units,
    pub(crate) cd_dual_escrow_id: Option<u64>,
    pub(crate) dual_id: u64,
    pub(crate) dual_seller: u8,
    pub(crate) dual_raw: bool,
    pub(crate) dual_good: u8,
    pub(crate) dual_required_units: Units,
    pub(crate) dual_payment_cred: Units,
    pub(crate) dual_buyer_bond_cred: Units,
    pub(crate) dual_seller_bond_cred: Units,
    pub(crate) dual_deadline_turn: u8,
    pub(crate) debt_repayment_cred: Units,
    pub(crate) escrow_finish_id: u64,
    pub(crate) escrow_use_preimage: bool,
    pub(crate) escrow_preimage_byte: u8,
    pub(crate) check_cash_id: u64,
    pub(crate) vote_tm: u8,
    pub(crate) vote_cc: u8,
    pub(crate) charter_role_idx: u8,
    pub(crate) charter_bid_cred: Units,
}

impl Default for BundleComposerFields {
    fn default() -> Self {
        Self {
            recipe_idx: 0,
            runs: 1,
            project_id: 1,
            batches: 1,
            swap_id: 1,
            swap_taker: 1,
            swap_maker_raw: false,
            swap_maker_good: 0,
            swap_maker_amount: 1_000,
            swap_taker_raw: false,
            swap_taker_good: 1,
            swap_taker_amount: 1_000,
            cd_counterparty: 1,
            cd_raw: false,
            cd_good: 0,
            cd_amount: 1_000,
            cd_dual_escrow_id: None,
            dual_id: 1,
            dual_seller: 1,
            dual_raw: false,
            dual_good: 1,
            dual_required_units: 1_000,
            dual_payment_cred: 2_000,
            dual_buyer_bond_cred: 500,
            dual_seller_bond_cred: 500,
            dual_deadline_turn: 0,
            debt_repayment_cred: 500,
            escrow_finish_id: 1,
            escrow_use_preimage: false,
            escrow_preimage_byte: 0x11,
            check_cash_id: 1,
            vote_tm: 0,
            vote_cc: 1,
            charter_role_idx: 0,
            charter_bid_cred: 200,
        }
    }
}

impl BundleComposerFields {
    pub(crate) fn charter_role(&self) -> CharterRole {
        match self.charter_role_idx % 3 {
            0 => CharterRole::ClearinghouseBroker,
            1 => CharterRole::CustomsInspector,
            _ => CharterRole::OracleAuditor,
        }
    }

    pub(crate) fn build_stage_op(
        &self,
        obs: &SeatObservation,
        section: BundleSection,
    ) -> league_seat_types::BundleDraftAction {
        use league_seat_types::BundleDraftAction;
        let seat = obs.seat;
        let n = obs.spec.seat_count.max(1);
        let other = |candidate: u8| -> u8 {
            let c = candidate % n;
            if c == seat && n > 1 {
                (seat + 1) % n
            } else {
                c
            }
        };
        let asset_of = |is_raw: bool, idx: u8| -> AssetId {
            let g = idx % n;
            if is_raw {
                AssetId::Raw(g)
            } else {
                AssetId::Refined(g)
            }
        };

        match section {
            BundleSection::ConverterRuns => BundleDraftAction::SetConverterRun(ConverterRunOrder {
                recipe_idx: self.recipe_idx,
                runs: self.runs,
            }),
            BundleSection::ProjectDeliveries => {
                BundleDraftAction::SetProjectDelivery(ProjectDeliveryOrder {
                    project_id: self.project_id,
                    batches: self.batches,
                })
            }
            BundleSection::AtomicSwaps => BundleDraftAction::StageAtomicSwap(AtomicSwapProposal {
                swap_id: self.swap_id.max(1),
                maker: seat,
                taker: other(self.swap_taker),
                maker_asset: asset_of(self.swap_maker_raw, self.swap_maker_good),
                maker_amount: self.swap_maker_amount.max(1),
                taker_asset: asset_of(self.swap_taker_raw, self.swap_taker_good),
                taker_amount: self.swap_taker_amount.max(1),
                domain_id: None,
            }),
            BundleSection::ContractDeliveries => {
                BundleDraftAction::StageContractDelivery(ContractDeliveryOrder {
                    counterparty: other(self.cd_counterparty),
                    good: asset_of(self.cd_raw, self.cd_good),
                    gross_amount: self.cd_amount.max(1),
                    domain_id: None,
                    dual_escrow_id: self.cd_dual_escrow_id,
                })
            }
            BundleSection::DualEscrows => BundleDraftAction::StageDualEscrow(DualEscrowProposal {
                proposal_id: self.dual_id.max(1),
                buyer: seat,
                seller: other(self.dual_seller),
                good: asset_of(self.dual_raw, self.dual_good),
                required_units: self.dual_required_units.max(1),
                payment_cred: self.dual_payment_cred.max(2),
                buyer_bond_cred: self.dual_buyer_bond_cred.max(1),
                seller_bond_cred: self.dual_seller_bond_cred.max(1),
                deadline_turn: if self.dual_deadline_turn == 0 {
                    obs.turn.saturating_add(2).min(HARD_TURN_CAP)
                } else {
                    self.dual_deadline_turn.min(HARD_TURN_CAP)
                },
                domain_id: None,
            }),
            BundleSection::DebtRepayment => {
                BundleDraftAction::SetDebtRepaymentCred(self.debt_repayment_cred.max(0))
            }
            BundleSection::EscrowFinishes => {
                BundleDraftAction::StageEscrowFinish(EscrowFinishUnlock {
                    escrow_id: self.escrow_finish_id.max(1),
                    preimage: if self.escrow_use_preimage {
                        Some(PreimageSecret([self.escrow_preimage_byte.max(1); 32]))
                    } else {
                        None
                    },
                })
            }
            BundleSection::CheckCashes => {
                BundleDraftAction::StageCheckCash(self.check_cash_id.max(1))
            }
            BundleSection::CouncilVote => {
                let tm = self.vote_tm % n;
                let mut cc = self.vote_cc % n;
                if cc == tm && n > 1 {
                    cc = (tm + 1) % n;
                }
                BundleDraftAction::SetCouncilVote(Some(CouncilVoteBallot {
                    trade_minister: tm,
                    cartel_chair: cc,
                }))
            }
            BundleSection::CharterBids => BundleDraftAction::StageCharterBid(CharterBidOrder {
                role: self.charter_role(),
                bid_cred: self.charter_bid_cred.max(0),
            }),
        }
    }

    pub(crate) fn build_clear_op(
        &self,
        section: BundleSection,
    ) -> league_seat_types::BundleDraftAction {
        use league_seat_types::BundleDraftAction;
        match section {
            BundleSection::ConverterRuns => BundleDraftAction::ClearConverterRuns,
            BundleSection::ProjectDeliveries => BundleDraftAction::ClearProjectDeliveries,
            BundleSection::AtomicSwaps => BundleDraftAction::ClearAtomicSwaps(None),
            BundleSection::ContractDeliveries => BundleDraftAction::ClearContractDeliveries(None),
            BundleSection::DualEscrows => BundleDraftAction::ClearDualEscrows(None),
            BundleSection::DebtRepayment => BundleDraftAction::SetDebtRepaymentCred(0),
            BundleSection::EscrowFinishes => BundleDraftAction::ClearEscrowFinishes(None),
            BundleSection::CheckCashes => BundleDraftAction::ClearCheckCashes(None),
            BundleSection::CouncilVote => BundleDraftAction::SetCouncilVote(None),
            BundleSection::CharterBids => BundleDraftAction::ClearCharterBids,
        }
    }
}

impl fmt::Debug for BundleComposerFields {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BundleComposerFields(<redacted>)")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum DiplomaticIntentKind {
    #[default]
    SpotOffer,
    AtomicSwap,
    EscrowDeal,
    CreditCheck,
    DiplomaticPledge,
}

pub(crate) const ALL_DIPLOMATIC_INTENTS: [DiplomaticIntentKind; 5] = [
    DiplomaticIntentKind::SpotOffer,
    DiplomaticIntentKind::AtomicSwap,
    DiplomaticIntentKind::EscrowDeal,
    DiplomaticIntentKind::CreditCheck,
    DiplomaticIntentKind::DiplomaticPledge,
];

impl DiplomaticIntentKind {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::SpotOffer => "SpotOffer",
            Self::AtomicSwap => "AtomicSwap",
            Self::EscrowDeal => "EscrowDeal",
            Self::CreditCheck => "CreditCheck",
            Self::DiplomaticPledge => "DiplomaticPledge",
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct WhisperComposerFields {
    pub(crate) intent_idx: usize,
    pub(crate) field_idx: usize,
    pub(crate) recipient_seat: u8,
    pub(crate) side_buy: bool,
    pub(crate) good_idx: u8,
    pub(crate) whole_units: u32,
    pub(crate) price_cred: Units,
    pub(crate) swap_units: Units,
    pub(crate) amount_cred: Units,
    pub(crate) honor_weight: Units,
}

impl Default for WhisperComposerFields {
    fn default() -> Self {
        Self {
            intent_idx: 0,
            field_idx: 0,
            recipient_seat: 1,
            side_buy: true,
            good_idx: 0,
            whole_units: 2,
            price_cred: 1_200,
            swap_units: 1_000,
            amount_cred: 2_000,
            honor_weight: 250,
        }
    }
}

impl WhisperComposerFields {
    pub(crate) fn selected_kind(&self) -> DiplomaticIntentKind {
        ALL_DIPLOMATIC_INTENTS[self.intent_idx % ALL_DIPLOMATIC_INTENTS.len()]
    }

    pub(crate) fn resolved_recipient(&self, obs: &SeatObservation) -> u8 {
        let n = obs.spec.seat_count.max(2);
        let candidate = self.recipient_seat % n;
        if candidate == obs.seat {
            (obs.seat + 1) % n
        } else {
            candidate
        }
    }

    pub(crate) fn build_header(&self, obs: &SeatObservation) -> IntentHeader {
        let n = obs.spec.seat_count.max(1);
        let g0 = self.good_idx % n;
        let g1 = (self.good_idx + 1) % n;
        let rec = self.resolved_recipient(obs);
        let t = obs.turn.max(1);
        let cancel_turn = t.saturating_add(4).clamp(2, HARD_TURN_CAP);
        let finish_turn = t.saturating_add(1).min(cancel_turn - 1);
        let exp_turn = t.saturating_add(3).clamp(1, HARD_TURN_CAP);
        let office_turn = (t.saturating_add(3) / 4)
            .saturating_mul(4)
            .clamp(4, HARD_TURN_CAP);

        match self.selected_kind() {
            DiplomaticIntentKind::SpotOffer => IntentHeader::SpotOffer {
                side: if self.side_buy {
                    OfferSide::Buy
                } else {
                    OfferSide::Sell
                },
                good: AssetId::Raw(g0),
                whole_units: self.whole_units.max(1),
                unit_price_cred: self.price_cred.max(1),
                domain_id: None,
            },
            DiplomaticIntentKind::AtomicSwap => IntentHeader::AtomicSwap {
                give_legs: alloc::vec![SwapLeg {
                    asset: AssetId::Raw(g0),
                    units: self.swap_units.max(1),
                }],
                receive_legs: alloc::vec![SwapLeg {
                    asset: AssetId::Refined(g1),
                    units: self.swap_units.max(1),
                }],
                swap_id: Some(1),
                domain_id: None,
            },
            DiplomaticIntentKind::EscrowDeal => IntentHeader::EscrowDeal {
                amount_cred: self.amount_cred.max(1),
                finish_after_turn: Some(finish_turn),
                cancel_after_turn: cancel_turn,
                condition_hex: Some(CommitmentHash([0xAB; 32])),
                bond: None,
            },
            DiplomaticIntentKind::CreditCheck => IntentHeader::CreditCheck {
                send_max_cred: self.amount_cred.max(1),
                deliver_min_cred: Some((self.amount_cred / 2).max(1)),
                due_turn: Some(t),
                expiration_turn: exp_turn,
            },
            DiplomaticIntentKind::DiplomaticPledge => IntentHeader::DiplomaticPledge {
                target: IntentTarget::VoteForSeat {
                    office_turn,
                    candidate: rec,
                },
                honor_weight: Some(self.honor_weight),
            },
        }
    }
}

impl fmt::Debug for WhisperComposerFields {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WhisperComposerFields(<redacted>)")
    }
}

/// Host-owned per-seat UI state passed into `league-seat-ui` strictly for one seat at a time.
///
/// Every non-scalar / text-bearing field stays `pub(crate)` behind typed accessors, and
/// [`Self::clear_for_hand_off`] drops all free text, drafts, notes, scrolls, and previews while
/// keeping only [`Self::active_tab`] and [`Self::selection`] (`docs/club-mode-design.md` §1.4).
#[derive(Clone, PartialEq, Eq, Default)]
pub struct SeatUiState {
    pub(crate) active_tab: CenterTab,
    pub(crate) selection: SeatUiSelection,
    pub(crate) public_scroll: usize,
    pub(crate) center_scroll: usize,
    pub(crate) drawer_scroll: usize,
    pub(crate) chronicle_scroll: usize,
    pub(crate) chronicle_receipt_idx: usize,
    pub(crate) chronicle_open: bool,
    pub(crate) ledger_drawer_open: bool,
    pub(crate) ledger_drawer_scroll: usize,
    pub(crate) help_open: bool,
    pub(crate) help_scroll: usize,
    pub(crate) ledger_proof: Option<LedgerProofView>,
    pub(crate) plain_codes: bool,
    pub(crate) no_color: bool,
    pub(crate) screen_reader: bool,
    pub(crate) remote_mode: bool,
    pub(crate) resume_digest_open: bool,
    pub(crate) screen_reader_scroll: usize,
    pub(crate) composer_edit_active: bool,
    pub(crate) whisper_edit_active: bool,
    pub(crate) notes_edit_active: bool,
    pub(crate) composer_draft: String,
    pub(crate) whisper_draft: String,
    pub(crate) notes_draft: String,
    pub(crate) market_fields: MarketComposerFields,
    pub(crate) bundle_fields: BundleComposerFields,
    pub(crate) whisper_fields: WhisperComposerFields,
    pub(crate) whisper_inbox: WhisperInboxSnapshot,
    pub(crate) tie_mode: PreviewTieMode,
    pub(crate) assumed_cancelled_offer_ids: Vec<u64>,
    pub(crate) assumed_bounced_check_ids: Vec<u64>,
    pub(crate) assume_cosign_swaps: bool,
    pub(crate) assume_cosign_dual_escrows: bool,
    pub(crate) assume_peer_deliveries: bool,
    pub(crate) include_draft_market_action: bool,
    pub(crate) staged_bundle: SealedOrderBundle,
    pub(crate) last_what_if: Option<WhatIfPreview>,
    pub(crate) clock_display: TurnClockDisplay,
}

impl SeatUiState {
    /// Creates a clean initial [`SeatUiState`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears every free-text field (`composer_draft`, `whisper_draft`, `notes_draft`), what-if
    /// toggle/preview, scroll offset, and modal flag ahead of a Curtain hand-off, retaining only
    /// `active_tab` and `selection`.
    pub fn clear_for_hand_off(&mut self) {
        let active_tab = self.active_tab;
        let selection = self.selection;
        let no_color = self.no_color;
        let screen_reader = self.screen_reader;
        let remote_mode = self.remote_mode;
        let ledger_proof = self.ledger_proof.clone();
        *self = Self::new();
        self.active_tab = active_tab;
        self.selection = selection;
        self.no_color = no_color;
        self.screen_reader = screen_reader;
        self.remote_mode = remote_mode;
        self.ledger_proof = ledger_proof;
    }

    /// Updates the delivered whisper inbox and relay notice displayed in Tab 4 (`Diplomatic Desk`).
    pub fn set_whisper_inbox(&mut self, inbox: WhisperInboxSnapshot) {
        self.whisper_inbox = inbox;
    }

    /// Returns the currently staged whisper inbox snapshot rendered in Tab 4 (`Diplomatic Desk`).
    #[must_use]
    pub const fn whisper_inbox(&self) -> &WhisperInboxSnapshot {
        &self.whisper_inbox
    }

    /// Updates only the whisper desk status banner without clearing previously fetched inbox messages.
    pub fn set_whisper_status(&mut self, status: Option<WhisperDeskStatus>) {
        self.whisper_inbox.last_status = status;
    }

    /// Sets public verified ledger metadata displayed only on request inside the ledger drawer.
    pub fn set_ledger_proof(&mut self, proof: Option<LedgerProofView>) {
        self.ledger_proof = proof;
    }

    /// Opens or closes the `[Verified on XRPL Ledger #...]` drawer modal.
    pub fn set_ledger_drawer_open(&mut self, open: bool) {
        self.ledger_drawer_open = open;
        if open {
            self.ledger_drawer_scroll = 0;
            self.screen_reader_scroll = 0;
            self.chronicle_open = false;
            self.help_open = false;
        }
    }

    /// Returns `true` when the `[Verified on XRPL Ledger #...]` drawer modal is open.
    #[must_use]
    pub const fn ledger_drawer_open(&self) -> bool {
        self.ledger_drawer_open
    }

    /// Opens or closes the `?` / `F1` keybinding & phase quick-reference help modal.
    pub fn set_help_open(&mut self, open: bool) {
        self.help_open = open;
        if open {
            self.help_scroll = 0;
            self.screen_reader_scroll = 0;
            self.chronicle_open = false;
            self.ledger_drawer_open = false;
        }
    }

    /// Returns `true` when the `?` / `F1` keybinding & phase quick-reference help modal is open.
    #[must_use]
    pub const fn help_open(&self) -> bool {
        self.help_open
    }

    /// Updates the host-supplied turn clock countdown display.
    pub fn set_clock_display(&mut self, clock: TurnClockDisplay) {
        self.clock_display = clock;
    }

    /// Returns the host-supplied turn clock countdown display.
    #[must_use]
    pub const fn clock_display(&self) -> TurnClockDisplay {
        self.clock_display
    }

    /// Applies one single character or Backspace key to this seat's private `notes_draft`
    /// (used by the host when restoring persisted private notes on Curtain unlock).
    pub fn apply_note_key(&mut self, key: SeatKeyEvent) {
        match key.code {
            SeatKeyCode::Backspace => {
                self.notes_draft.pop();
            }
            SeatKeyCode::Char(ch)
                if !key.modifiers.ctrl
                    && !ch.is_control()
                    && self.notes_draft.chars().count() < 240 =>
            {
                self.notes_draft.push(ch);
            }
            _ => {}
        }
    }

    /// Updates the host-validated staged [`SealedOrderBundle`] mirrored in Tab 2 and Tab 3.
    pub fn set_staged_bundle(&mut self, bundle: SealedOrderBundle) {
        self.staged_bundle = bundle;
    }

    /// Stores the latest host-computed [`WhatIfPreview`] result (or clears it with `None`).
    pub fn set_what_if_preview(&mut self, preview: Option<WhatIfPreview>) {
        self.last_what_if = preview;
    }

    /// Sets whether the Sweep Chronicle modal is open.
    pub fn set_chronicle_open(&mut self, open: bool) {
        self.chronicle_open = open;
        if open {
            self.chronicle_scroll = 0;
            self.screen_reader_scroll = 0;
            self.ledger_drawer_open = false;
            self.help_open = false;
        }
    }

    /// Sets whether commodity labels render as plain 3-letter codes (`true`) or in-world names (`false`).
    pub fn set_plain_codes(&mut self, plain_codes: bool) {
        self.plain_codes = plain_codes;
    }

    /// Sets whether ANSI palette colors are suppressed (`NO_COLOR` / `--no-color`).
    pub fn set_no_color(&mut self, enabled: bool) {
        self.no_color = enabled;
    }

    /// Sets whether `--screen-reader` linear plain-text rendering is enabled.
    pub fn set_screen_reader(&mut self, enabled: bool) {
        self.screen_reader = enabled;
    }

    /// Marks whether this seat UI is driven by a Remote Game Mode (`--join`) session.
    pub fn set_remote_mode(&mut self, enabled: bool) {
        self.remote_mode = enabled;
    }

    /// Opens or collapses the deterministic `"Previously This Season"` resume digest.
    pub fn set_resume_digest_open(&mut self, open: bool) {
        self.resume_digest_open = open;
        if open {
            self.center_scroll = 0;
            self.screen_reader_scroll = 0;
        }
    }

    /// Toggles the `"Previously This Season"` resume digest visibility.
    pub fn toggle_resume_digest(&mut self) {
        self.set_resume_digest_open(!self.resume_digest_open);
    }

    /// Returns `true` when ANSI palette colors are suppressed (`NO_COLOR` / `--no-color`).
    #[must_use]
    pub const fn no_color(&self) -> bool {
        self.no_color
    }

    /// Returns `true` when `--screen-reader` linear plain-text rendering is active.
    #[must_use]
    pub const fn screen_reader(&self) -> bool {
        self.screen_reader
    }

    /// Returns `true` when running in Remote Game Mode (`--join`), where `t` refreshes the inbox.
    #[must_use]
    pub const fn remote_mode(&self) -> bool {
        self.remote_mode
    }

    /// Returns `true` when the `"Previously This Season"` resume digest is expanded.
    #[must_use]
    pub const fn resume_digest_open(&self) -> bool {
        self.resume_digest_open
    }

    /// Returns `true` while personal scratchpad note editing (`n`) is active.
    #[must_use]
    pub const fn notes_edit_active(&self) -> bool {
        self.notes_edit_active
    }

    /// Returns the vertical scroll offset used by `--screen-reader` linear turn views.
    #[must_use]
    pub const fn screen_reader_scroll(&self) -> usize {
        self.screen_reader_scroll
    }

    /// Returns the currently selected center tab.
    #[must_use]
    pub const fn active_tab(&self) -> CenterTab {
        self.active_tab
    }

    /// Returns the current [`SeatUiSelection`] indices.
    #[must_use]
    pub const fn selection(&self) -> SeatUiSelection {
        self.selection
    }

    /// Returns the active free-text composer draft buffer.
    #[must_use]
    pub fn composer_draft(&self) -> &str {
        &self.composer_draft
    }

    /// Returns the active free-text whisper buffer.
    #[must_use]
    pub fn whisper_draft(&self) -> &str {
        &self.whisper_draft
    }

    /// Clears the active free-text whisper buffer after a successful send.
    pub fn clear_whisper_draft(&mut self) {
        self.whisper_draft.clear();
    }

    /// Returns the active personal free-text notes buffer.
    #[must_use]
    pub fn notes_draft(&self) -> &str {
        &self.notes_draft
    }

    /// Returns `true` when the Sweep Chronicle modal is open.
    #[must_use]
    pub const fn chronicle_open(&self) -> bool {
        self.chronicle_open
    }

    /// Returns `true` when plain 3-letter tickers are displayed instead of in-world names.
    #[must_use]
    pub const fn plain_codes(&self) -> bool {
        self.plain_codes
    }

    /// Returns the cached host-computed [`WhatIfPreview`], if any.
    #[must_use]
    pub const fn what_if_preview(&self) -> Option<&WhatIfPreview> {
        self.last_what_if.as_ref()
    }

    /// Returns the host-synced staged [`SealedOrderBundle`].
    #[must_use]
    pub const fn staged_bundle(&self) -> &SealedOrderBundle {
        &self.staged_bundle
    }
}

impl fmt::Debug for SeatUiState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SeatUiState")
            .field("active_tab", &self.active_tab)
            .field("selection", &self.selection)
            .field("chronicle_open", &self.chronicle_open)
            .field("help_open", &self.help_open)
            .field("plain_codes", &self.plain_codes)
            .field("clock_display", &self.clock_display)
            .field("composer_draft", &"<redacted>")
            .field("whisper_draft", &"<redacted>")
            .field("notes_draft", &"<redacted>")
            .field("market_fields", &self.market_fields)
            .field("bundle_fields", &self.bundle_fields)
            .field("staged_bundle", &self.staged_bundle)
            .field(
                "last_what_if",
                &self.last_what_if.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// Complete step result emitted by `handle_seat_key` without mutating host or engine state.
#[derive(Clone, PartialEq, Eq)]
pub struct SeatUiStep {
    /// Updated screen view model for the host to draw.
    pub view: SeatScreenView,
    /// Updated per-seat UI state owned by the host.
    pub state: SeatUiState,
    /// Optional seat-to-host intent for validation and application.
    pub intent: Option<SeatIntent>,
}

impl fmt::Debug for SeatUiStep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SeatUiStep")
            .field("view", &"<redacted>")
            .field("state", &self.state)
            .field("intent", &self.intent)
            .finish()
    }
}

/// Interactive Lobby outcome returned alongside the rendered view by `handle_lobby_key`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LobbyAction {
    /// Stay in the Lobby and keep editing options.
    #[default]
    None,
    /// Player confirmed starting the Club Mode table with the configured options.
    StartSeason,
    /// Player requested quitting the Lobby before starting a table.
    Quit,
}

/// Pure UI configuration state for the Club Mode pre-game Lobby (`docs/club-mode-design.md` §1.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LobbyState {
    pub(crate) seat_count: u8,
    pub(crate) human_seats: [bool; 6],
    pub(crate) seed_text: String,
    pub(crate) untimed: bool,
    pub(crate) turn_clock_secs: u16,
    pub(crate) pins_enabled: bool,
    pub(crate) focus_row: usize,
}

impl Default for LobbyState {
    fn default() -> Self {
        Self::new()
    }
}

impl LobbyState {
    /// Creates a default 4-seat Club Mode Lobby (`Seat 0` Human, `Seats 1..=3` ClubBot, `seed = 1`,
    /// `210 s` whole-turn clock, PINs off).
    #[must_use]
    pub fn new() -> Self {
        Self {
            seat_count: 4,
            human_seats: [true, false, false, false, false, false],
            seed_text: "1".to_owned(),
            untimed: false,
            turn_clock_secs: 210,
            pins_enabled: false,
            focus_row: 0,
        }
    }

    pub(crate) const fn seed_row_idx(&self) -> usize {
        1 + (self.seat_count as usize)
    }

    pub(crate) const fn clock_row_idx(&self) -> usize {
        self.seed_row_idx() + 1
    }

    pub(crate) const fn pins_row_idx(&self) -> usize {
        self.clock_row_idx() + 1
    }

    pub(crate) const fn start_row_idx(&self) -> usize {
        self.pins_row_idx() + 1
    }

    pub(crate) const fn total_rows(&self) -> usize {
        self.start_row_idx() + 1
    }

    /// Configured table seat count (`4..=6`).
    #[must_use]
    pub const fn seat_count(&self) -> u8 {
        self.seat_count
    }

    /// Returns `true` when `seat` is configured as `Human`, `false` for `ClubBot`.
    #[must_use]
    pub fn seat_is_human(&self, seat: Seat) -> bool {
        let idx = usize::from(seat.0);
        idx < usize::from(self.seat_count) && self.human_seats[idx]
    }

    /// Returns ordered `Human` seat indices (`0..seat_count`).
    #[must_use]
    pub fn human_seat_indices(&self) -> Vec<u8> {
        (0..self.seat_count)
            .filter(|&s| self.human_seats[usize::from(s)])
            .collect()
    }

    /// Current raw digits entered for the table layout seed (`"1"` by default).
    #[must_use]
    pub fn seed_text(&self) -> &str {
        &self.seed_text
    }

    /// Returns `true` if Lobby configured untimed hot-seat turns.
    #[must_use]
    pub const fn untimed(&self) -> bool {
        self.untimed
    }

    /// Configured timed turn budget in seconds (`180..=300`, `210` default).
    #[must_use]
    pub const fn turn_clock_secs(&self) -> u16 {
        self.turn_clock_secs
    }

    /// Returns `true` if Lobby enabled 4-digit table-local Curtain PINs.
    #[must_use]
    pub const fn pins_enabled(&self) -> bool {
        self.pins_enabled
    }

    /// Returns the currently highlighted Lobby row index.
    #[must_use]
    pub const fn focus_row(&self) -> usize {
        self.focus_row
    }

    /// Steps seat count (`4..=6`) up or down, clamping `focus_row` cleanly.
    pub fn set_seat_count_step(&mut self, increase: bool) {
        if increase {
            self.seat_count = if self.seat_count >= 6 {
                4
            } else {
                self.seat_count + 1
            };
        } else if self.seat_count <= 4 {
            self.seat_count = 6;
        } else {
            self.seat_count -= 1;
        }
        let max_row = self.total_rows().saturating_sub(1);
        if self.focus_row > max_row {
            self.focus_row = max_row;
        }
    }

    /// Toggles `seat` between `Human` and `ClubBot`.
    pub fn toggle_seat_role(&mut self, seat: Seat) {
        let idx = usize::from(seat.0);
        if idx < 6 {
            self.human_seats[idx] = !self.human_seats[idx];
        }
    }

    /// Explicitly sets untimed (`true`) or timed (`false`) mode in the Lobby.
    pub fn set_untimed(&mut self, untimed: bool) {
        self.untimed = untimed;
    }

    /// Explicitly toggles 4-digit Curtain PINs in the Lobby.
    pub fn set_pins_enabled(&mut self, enabled: bool) {
        self.pins_enabled = enabled;
    }
}

/// Result returned by `handle_lobby_key`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LobbyStep {
    /// Updated Lobby screen view model.
    pub view: SeatScreenView,
    /// Updated Lobby configuration state.
    pub state: LobbyState,
    /// Resulting action (`None`, `StartSeason`, or `Quit`).
    pub action: LobbyAction,
}

/// Active tab inside the 4-tab End-of-Season summary screen (`TurnPhase::Completed`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EndOfSeasonTab {
    /// Tab 1: Ranked `FinalScoreboard`.
    #[default]
    Scoreboard,
    /// Tab 2: All seats' unsealed Turn-1 `PrivateMandate` cards and `MandateBonus`.
    Mandates,
    /// Tab 3: `2026-11-16` `HoldingMark` close-marking splits & `SeatSeasonMetrics`.
    SeasonMetrics,
    /// Tab 4: Interactive `SeasonReplayLog` export and `.seal` wipe trigger.
    ReplayExport,
}

pub(crate) const ALL_END_OF_SEASON_TABS: [EndOfSeasonTab; 4] = [
    EndOfSeasonTab::Scoreboard,
    EndOfSeasonTab::Mandates,
    EndOfSeasonTab::SeasonMetrics,
    EndOfSeasonTab::ReplayExport,
];

impl EndOfSeasonTab {
    /// Human-readable label for this End-of-Season tab.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Scoreboard => "1: Scoreboard",
            Self::Mandates => "2: Mandates",
            Self::SeasonMetrics => "3: Metrics & Marks",
            Self::ReplayExport => "4: Replay Export",
        }
    }

    pub(crate) const fn next(self) -> Self {
        match self {
            Self::Scoreboard => Self::Mandates,
            Self::Mandates => Self::SeasonMetrics,
            Self::SeasonMetrics => Self::ReplayExport,
            Self::ReplayExport => Self::Scoreboard,
        }
    }

    pub(crate) const fn prev(self) -> Self {
        match self {
            Self::Scoreboard => Self::ReplayExport,
            Self::Mandates => Self::Scoreboard,
            Self::SeasonMetrics => Self::Mandates,
            Self::ReplayExport => Self::SeasonMetrics,
        }
    }
}

/// UI navigation state for the 4-tab End-of-Season screen (`TurnPhase::Completed`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EndOfSeasonUiState {
    pub(crate) active_tab: EndOfSeasonTab,
    pub(crate) scroll: usize,
    pub(crate) plain_codes: bool,
    pub(crate) no_color: bool,
    pub(crate) screen_reader: bool,
}

impl EndOfSeasonUiState {
    /// Creates initial End-of-Season UI state focused on Tab 1 (`Scoreboard`).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            active_tab: EndOfSeasonTab::Scoreboard,
            scroll: 0,
            plain_codes: false,
            no_color: false,
            screen_reader: false,
        }
    }

    /// Returns the currently active End-of-Season tab.
    #[must_use]
    pub const fn active_tab(&self) -> EndOfSeasonTab {
        self.active_tab
    }

    /// Returns the vertical scroll offset inside the End-of-Season panel.
    #[must_use]
    pub const fn scroll(&self) -> usize {
        self.scroll
    }

    /// Returns whether plain 3-letter tickers are shown on close marks.
    #[must_use]
    pub const fn plain_codes(&self) -> bool {
        self.plain_codes
    }

    /// Returns whether ANSI palette colors are suppressed on End-of-Season screens.
    #[must_use]
    pub const fn no_color(&self) -> bool {
        self.no_color
    }

    /// Sets whether ANSI palette colors are suppressed on End-of-Season screens.
    pub fn set_no_color(&mut self, enabled: bool) {
        self.no_color = enabled;
    }

    /// Returns whether `--screen-reader` linear plain-text rendering is enabled.
    #[must_use]
    pub const fn screen_reader(&self) -> bool {
        self.screen_reader
    }

    /// Sets whether `--screen-reader` linear plain-text rendering is enabled.
    pub fn set_screen_reader(&mut self, enabled: bool) {
        self.screen_reader = enabled;
    }
}

/// Step result emitted by `handle_end_of_season_key`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndOfSeasonStep {
    /// Updated End-of-Season screen view model.
    pub view: SeatScreenView,
    /// Updated navigation state.
    pub state: EndOfSeasonUiState,
    /// Optional host intent (`ExportReplay` or `Quit`).
    pub intent: Option<SeatIntent>,
}
