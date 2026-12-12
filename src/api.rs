use std::ops::RangeInclusive;

use blau_api::{GameAPI, PlayerInfo, Result};
use serde::{Deserialize, Serialize};

use crate::{
    agent::{Agent, create_agent},
    game::{self, BoardState, GameState, Player, TurnAction, TurnPhase, TurnState},
};

#[derive(Serialize)]
struct OtherPlayer {
    idx: usize,
    cash: usize,
    stocks: usize,
    tiles: usize,
}

/// View of the game state for a specific player.
#[derive(Serialize)]
struct PlayerView<'a> {
    board: &'a BoardState,
    player: &'a Player,
    other_players: Vec<OtherPlayer>,
    turn: &'a TurnState,
    tiles_left: usize,
    actions: &'a [(usize, TurnAction)],
}

/// Final data to store for viewing completed games.
#[derive(Serialize, Deserialize)]
struct FinalState {
    board: BoardState,
    players: Vec<Player>,
    turn: TurnState,
    round_scores: Vec<Vec<usize>>,
}

pub struct AcquireAPI {
    // Current game state
    state: GameState,
    // Player IDs in the same order as agents
    player_ids: Vec<String>,
    // None if human player
    agents: Vec<Option<Box<dyn Agent + Send>>>,
    // Player i, round j
    round_scores: Vec<Vec<usize>>,
    // History of player actions
    actions: Vec<(usize, TurnAction)>,
    // Indicates if the game is over
    game_over: bool,
}

impl AcquireAPI {
    fn curr_player_idx(&self) -> usize {
        match self.state.turn_state.phase {
            TurnPhase::ResolveMerger(_, _, idx) => idx,
            _ => self.state.turn_state.player,
        }
    }
    fn view(&self, player_idx: usize) -> Result<String> {
        let other_players = self
            .state
            .players
            .iter()
            .enumerate()
            .filter_map(|(idx, p)| {
                if idx != player_idx {
                    Some(OtherPlayer {
                        idx,
                        cash: p.cash,
                        stocks: p.total_shares(),
                        tiles: p.num_tiles(),
                    })
                } else {
                    None
                }
            })
            .collect();
        let data = PlayerView {
            board: &self.state.board,
            player: &self.state.players[player_idx],
            other_players,
            turn: &self.state.turn_state,
            tiles_left: self.state.num_unclaimed_tiles(),
            actions: &self.actions,
        };
        Ok(serde_json::to_string(&data)?)
    }
    fn do_action(
        &mut self,
        action: TurnAction,
        notice_cb: &mut dyn FnMut(&str, &str),
    ) -> Result<()> {
        self.actions.push((self.curr_player_idx(), action.clone()));
        self.game_over = self.state.take_turn(action)?;
        // If this was the end of the round, record scores.
        if let TurnState {
            player: 0,
            phase: TurnPhase::PlaceTile(_),
        } = self.state.turn_state
        {
            self.round_scores.push(
                (0..self.player_ids.len())
                    .map(|i| self.state.player_value(i))
                    .collect(),
            );
        }
        // Notify all human players of the action.
        for idx in self.human_player_idxs() {
            notice_cb(self.player_ids[idx].as_str(), self.view(idx)?.as_str());
        }
        Ok(())
    }
    fn human_player_idxs(&self) -> impl Iterator<Item = usize> + '_ {
        self.agents.iter().enumerate().filter_map(
            |(idx, agent)| {
                if agent.is_none() { Some(idx) } else { None }
            },
        )
    }
    fn process_agents(&mut self, notice_cb: &mut dyn FnMut(&str, &str)) -> Result<()> {
        while !self.game_over
            && let Some(ai) = &self.agents[self.curr_player_idx()]
        {
            let action = ai.choose_action(&self.state);
            self.do_action(action, notice_cb)?;
        }
        Ok(())
    }
}
impl GameAPI for AcquireAPI {
    fn player_count_range() -> RangeInclusive<usize> {
        2..=6
    }

    fn init(players: &[PlayerInfo], _params: Option<&str>) -> Result<Self> {
        if !Self::player_count_range().contains(&players.len()) {
            return Err(format!("Invalid number of players: {}", players.len()).into());
        }
        let chain_names: [String; game::MAX_NUM_CHAINS] = [
            "Fairview".into(),
            "Majestic".into(),
            "Renaissance".into(),
            "Victoria".into(),
            "Phoenix".into(),
            "Diamond".into(),
            "Globe".into(),
        ];
        let mut rng = rand::rng();
        let state = GameState::new(players.len(), &mut rng, chain_names);
        let player_ids = players.iter().map(|p| p.id.clone()).collect();
        let agents = players.iter().map(|p| p.level.map(create_agent)).collect();
        let initial_scores = (0..players.len()).map(|i| state.player_value(i)).collect();
        Ok(Self {
            state,
            player_ids,
            agents,
            round_scores: vec![initial_scores],
            actions: vec![],
            game_over: false,
        })
    }

    fn restore(player_ids: &[String], final_state: &str) -> Result<Self> {
        let fs: FinalState = serde_json::from_str(final_state)?;
        let state = GameState::from_parts(fs.board, fs.players, fs.turn, vec![]);
        Ok(Self {
            state,
            player_ids: player_ids.to_vec(),
            agents: vec![],
            round_scores: fs.round_scores,
            actions: vec![],
            game_over: true,
        })
    }

    fn start(&mut self, game_id: i64, notice_cb: &mut dyn FnMut(&str, &str)) -> Result<()> {
        let msg = format!(r#"{{"action": "start", "game_id": {game_id}}}"#);
        for idx in self.human_player_idxs() {
            notice_cb(self.player_ids[idx].as_str(), &msg);
        }
        // Advance to wait for the next player action.
        self.process_agents(notice_cb)?;
        Ok(())
    }

    fn process_action(
        &mut self,
        action: &str,
        notice_cb: &mut dyn FnMut(&str, &str),
    ) -> Result<()> {
        if self.game_over {
            return Err("Game is over".into());
        }
        let action: TurnAction = serde_json::from_str(action)?;
        self.do_action(action, notice_cb)?;
        // Advance to wait for the next player action.
        self.process_agents(notice_cb)?;
        Ok(())
    }

    fn is_game_over(&self) -> bool {
        self.game_over
    }

    fn final_state(&self) -> Result<String> {
        if !self.game_over {
            return Err("Game is not finished".into());
        }
        let fs = FinalState {
            board: self.state.board.clone(),
            players: self.state.players.clone(),
            turn: self.state.turn_state.clone(),
            round_scores: self.round_scores.clone(),
        };
        Ok(serde_json::to_string(&fs)?)
    }

    fn player_view(&self, player_id: &str) -> Result<String> {
        let player_idx = self
            .player_ids
            .iter()
            .position(|id| id == player_id)
            .ok_or("Unknown player ID")?;
        self.view(player_idx)
    }

    fn current_player_id(&self) -> &str {
        self.player_ids[self.curr_player_idx()].as_str()
    }

    fn player_scores(&self) -> Vec<i32> {
        (0..self.player_ids.len())
            .map(|i| self.state.player_value(i) as i32)
            .collect()
    }
}

#[test]
fn exercise_api() {
    let players = vec![PlayerInfo::human("foo"), PlayerInfo::ai("bot", 1, 5)];
    let mut game: AcquireAPI =
        GameAPI::init(&players, Some(r#"{"named_layout": "first"}"#)).unwrap();
    let mut num_notices = 0;
    game.start(1234, &mut |id, msg| {
        assert_eq!(id, "foo");
        if num_notices == 0 {
            assert_eq!(msg, "{\"action\": \"start\", \"game_id\": 1234}");
        } else {
            assert!(msg.starts_with("{"));
        }
        num_notices += 1;
    })
    .unwrap();

    let view_json = game.player_view("foo").unwrap();
    assert!(view_json.starts_with("{"));

    num_notices = 0;
    game.process_action(r#"{"PlaceTile": 0}"#, &mut |id, msg| {
        assert_eq!(id, "foo");
        assert!(msg.starts_with("{"));
        num_notices += 1;
    })
    .unwrap();
    // At least one notice should have been sent, maybe more if the bot played.
    assert!(num_notices > 0);
}
