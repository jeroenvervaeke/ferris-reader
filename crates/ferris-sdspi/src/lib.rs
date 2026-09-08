//! Sans-I/O SD-card SPI protocol.
//!
//! This crate performs no I/O and contains no async code or hardware traits.
//! [`Init`] emits protocol [`Action`]s and consumes the raw bytes returned by
//! a transport. Read and write operations are described by [`ReadPlan`] and
//! [`WritePlan`]; the transport owns chip-select, clocks, DMA, and timeouts.

#![cfg_attr(not(test), no_std)]

/// SD logical block size.
pub const BLOCK_LEN: usize = 512;
/// CMD6 switch-function status length.
pub const SWITCH_STATUS_LEN: usize = 64;
/// Start token for a single read or write block.
pub const DATA_START_BLOCK: u8 = 0xFE;
/// Start token for each block in a multi-block write.
pub const WRITE_MULTIPLE_TOKEN: u8 = 0xFC;
/// Stop token for a multi-block write.
pub const STOP_TRAN_TOKEN: u8 = 0xFD;

const R1_IDLE: u8 = 0x01;
const R1_READY: u8 = 0x00;
const CMD6_CHECK_HIGH_SPEED: u32 = 0x00FF_FFF1;
const CMD6_SWITCH_HIGH_SPEED: u32 = 0x80FF_FFF1;

/// Bus speed requested by the protocol state machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Speed {
    /// Card acquisition, at or below 400 kHz.
    Identification,
    /// Default-speed SPI, at or below 25 MHz.
    Default,
    /// High-speed SPI, at or below 50 MHz.
    High,
}

/// Response bytes an SD command is expected to produce.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Response {
    /// One-byte R1 response.
    R1,
    /// R1 followed by four OCR bytes.
    R3,
    /// R1 followed by four interface-condition bytes.
    R7,
    /// R1 followed by a token, payload, and CRC16.
    Data(usize),
}

impl Response {
    /// The largest `Data(len)` any protocol state emits: the CMD6 switch
    /// status ([`SWITCH_STATUS_LEN`]; CMD9's CSD is 16). Block payloads never
    /// travel through a `Response` — transports read them straight into the
    /// caller's buffer — so shells size their response scratch with this, not
    /// [`BLOCK_LEN`].
    pub const MAX_DATA_LEN: usize = SWITCH_STATUS_LEN;
}

/// One synchronous instruction from the protocol core to its I/O shell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Reconfigure the physical bus speed.
    SetSpeed(Speed),
    /// Produce idle clocks with CS either selected or deselected.
    Clock {
        /// Number of bytes' worth of clocks.
        bytes: usize,
        /// Whether CS is asserted while clocking.
        selected: bool,
    },
    /// Send a command and return the requested raw response window.
    Command {
        /// Command to frame and transmit.
        command: Command,
        /// Expected response shape.
        response: Response,
    },
}

/// An SD command before SPI framing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Command {
    index: u8,
    argument: u32,
}

impl Command {
    /// Create a command with a six-bit SD command index.
    pub const fn new(index: u8, argument: u32) -> Self {
        Self {
            index: index & 0x3F,
            argument,
        }
    }

    /// Command index.
    pub const fn index(self) -> u8 {
        self.index
    }

    /// Command argument.
    pub const fn argument(self) -> u32 {
        self.argument
    }

    /// Encode the six bytes sent on an SD SPI bus, including CRC7.
    pub const fn frame(self) -> [u8; 6] {
        // `const fn` (like `new`): a command with constant index/argument —
        // all of init's — folds to its six literal wire bytes at compile time
        // instead of re-running the 40-step CRC7 loop per transmission.
        let head = [
            0x40 | self.index,
            (self.argument >> 24) as u8,
            (self.argument >> 16) as u8,
            (self.argument >> 8) as u8,
            self.argument as u8,
        ];
        [head[0], head[1], head[2], head[3], head[4], crc7(&head)]
    }
}

/// Card block-address interpretation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Addressing {
    /// SDSC cards address bytes in commands.
    Byte,
    /// SDHC/SDXC cards address 512-byte blocks in commands.
    Block,
}

/// Card information established during initialization.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Card {
    size_bytes: u64,
    addressing: Addressing,
    speed: Speed,
}

impl Card {
    /// Capacity in bytes.
    pub const fn size_bytes(self) -> u64 {
        self.size_bytes
    }

    /// Card command-address interpretation.
    pub const fn addressing(self) -> Addressing {
        self.addressing
    }

    /// Negotiated transfer speed.
    pub const fn speed(self) -> Speed {
        self.speed
    }

    fn argument(self, block: u32) -> Result<u32, Error> {
        match self.addressing {
            Addressing::Block => Ok(block),
            Addressing::Byte => block
                .checked_mul(BLOCK_LEN as u32)
                .ok_or(Error::AddressOverflow),
        }
    }
}

/// Protocol or peer error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// No complete R1 response appeared in the supplied bytes.
    MissingResponse,
    /// The card returned an unexpected R1 value.
    Response(u8),
    /// A fixed-size response was truncated.
    Truncated,
    /// CMD8 did not echo the requested voltage/check pattern.
    InterfaceCondition,
    /// Initialization exceeded its configured poll limit.
    InitTimeout,
    /// The card is not a supported SD v2 high-capacity layout.
    UnsupportedCard,
    /// A data response did not begin with the start token.
    DataToken(u8),
    /// A data payload failed CRC16 validation.
    Crc { received: u16, calculated: u16 },
    /// The card advertised high speed but rejected the switch.
    HighSpeedSwitch(u8),
    /// A byte-addressed command overflowed its 32-bit argument.
    AddressOverflow,
    /// An operation was requested with zero blocks.
    EmptyTransfer,
    /// A write data-response token was not accepted.
    WriteRejected(u8),
    /// The card remained busy after a write.
    WriteBusy,
}

/// Progress returned after feeding bytes into [`Init`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    /// More actions remain.
    Pending,
    /// Initialization completed.
    Ready(Card),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InitState {
    SetIdentification,
    Preamble,
    Cmd0,
    Cmd59,
    Cmd8,
    Cmd55,
    Acmd41,
    Cmd58,
    Cmd9,
    SetDefaultBeforeSwitch,
    Cmd6Check,
    Cmd6Switch,
    Cmd58AfterSwitch,
    SetTransfer,
    Done,
}

/// SD-card initialization and optional high-speed negotiation state machine.
pub struct Init {
    state: InitState,
    polls: u16,
    max_polls: u16,
    request_high_speed: bool,
    addressing: Addressing,
    size_bytes: u64,
    transfer_speed: Speed,
}

impl Init {
    /// Start initialization. `max_polls` bounds CMD0/ACMD41 retries.
    pub const fn new(request_high_speed: bool, max_polls: u16) -> Self {
        Self {
            state: InitState::SetIdentification,
            polls: 0,
            max_polls,
            request_high_speed,
            addressing: Addressing::Block,
            size_bytes: 0,
            transfer_speed: Speed::Default,
        }
    }

    /// Return the action currently required, or `None` after completion.
    pub const fn action(&self) -> Option<Action> {
        let action = match self.state {
            InitState::SetIdentification => Action::SetSpeed(Speed::Identification),
            InitState::Preamble => Action::Clock {
                bytes: 10,
                selected: false,
            },
            InitState::Cmd0 => command(0, 0, Response::R1),
            InitState::Cmd59 => command(59, 1, Response::R1),
            InitState::Cmd8 => command(8, 0x1AA, Response::R7),
            InitState::Cmd55 => command(55, 0, Response::R1),
            InitState::Acmd41 => command(41, 0x4110_0000, Response::R1),
            InitState::Cmd58 => command(58, 0, Response::R3),
            InitState::Cmd9 => command(9, 0, Response::Data(16)),
            InitState::SetDefaultBeforeSwitch => Action::SetSpeed(Speed::Default),
            InitState::Cmd6Check => {
                command(6, CMD6_CHECK_HIGH_SPEED, Response::Data(SWITCH_STATUS_LEN))
            }
            InitState::Cmd6Switch => {
                command(6, CMD6_SWITCH_HIGH_SPEED, Response::Data(SWITCH_STATUS_LEN))
            }
            InitState::Cmd58AfterSwitch => command(58, 0, Response::R3),
            InitState::SetTransfer => Action::SetSpeed(self.transfer_speed),
            InitState::Done => return None,
        };
        Some(action)
    }

    /// Supply the bytes produced by the current action and advance the state.
    pub fn accept(&mut self, input: &[u8]) -> Result<Progress, Error> {
        match self.state {
            InitState::SetIdentification => self.state = InitState::Preamble,
            InitState::Preamble => self.state = InitState::Cmd0,
            InitState::Cmd0 => {
                if parse_r1(input)?.0 == R1_IDLE {
                    self.state = InitState::Cmd59;
                } else {
                    self.retry(InitState::Cmd0)?;
                }
            }
            InitState::Cmd59 => {
                expect_r1(input, R1_IDLE)?;
                self.state = InitState::Cmd8;
            }
            InitState::Cmd8 => {
                let (r1, data) = parse_register(input)?;
                if r1 != R1_IDLE {
                    return Err(Error::Response(r1));
                }
                if data != 0x0000_01AA {
                    return Err(Error::InterfaceCondition);
                }
                self.state = InitState::Cmd55;
            }
            InitState::Cmd55 => {
                let (r1, _) = parse_r1(input)?;
                if r1 != R1_IDLE && r1 != R1_READY {
                    return Err(Error::Response(r1));
                }
                self.state = InitState::Acmd41;
            }
            InitState::Acmd41 => match parse_r1(input)?.0 {
                R1_READY => self.state = InitState::Cmd58,
                R1_IDLE => self.retry(InitState::Cmd55)?,
                r1 => return Err(Error::Response(r1)),
            },
            InitState::Cmd58 => {
                let (r1, ocr) = parse_register(input)?;
                if r1 != R1_READY {
                    return Err(Error::Response(r1));
                }
                if ocr & (1 << 31) == 0 {
                    return Err(Error::UnsupportedCard);
                }
                self.addressing = if ocr & (1 << 30) != 0 {
                    Addressing::Block
                } else {
                    Addressing::Byte
                };
                self.state = InitState::Cmd9;
            }
            InitState::Cmd9 => {
                expect_r1(input, R1_READY)?;
                let csd = parse_data(input, 16)?;
                self.size_bytes = parse_csd_size(csd)?;
                self.state = if self.request_high_speed {
                    InitState::SetDefaultBeforeSwitch
                } else {
                    InitState::SetTransfer
                };
            }
            InitState::SetDefaultBeforeSwitch => self.state = InitState::Cmd6Check,
            InitState::Cmd6Check => {
                expect_r1(input, R1_READY)?;
                let status = parse_data(input, SWITCH_STATUS_LEN)?;
                self.state = if status[13] & 0x02 != 0 {
                    InitState::Cmd6Switch
                } else {
                    InitState::SetTransfer
                };
            }
            InitState::Cmd6Switch => {
                expect_r1(input, R1_READY)?;
                let status = parse_data(input, SWITCH_STATUS_LEN)?;
                if status[16] & 0x0F != 1 {
                    return Err(Error::HighSpeedSwitch(status[16]));
                }
                self.transfer_speed = Speed::High;
                self.state = InitState::SetTransfer;
            }
            InitState::Cmd58AfterSwitch => {
                let (r1, _) = parse_register(input)?;
                if r1 != R1_READY {
                    return Err(Error::Response(r1));
                }
                self.state = InitState::Done;
                return Ok(Progress::Ready(Card {
                    size_bytes: self.size_bytes,
                    addressing: self.addressing,
                    speed: self.transfer_speed,
                }));
            }
            InitState::SetTransfer => {
                if self.transfer_speed == Speed::High {
                    self.state = InitState::Cmd58AfterSwitch;
                } else {
                    self.state = InitState::Done;
                    return Ok(Progress::Ready(Card {
                        size_bytes: self.size_bytes,
                        addressing: self.addressing,
                        speed: self.transfer_speed,
                    }));
                }
            }
            InitState::Done => {
                return Ok(Progress::Ready(Card {
                    size_bytes: self.size_bytes,
                    addressing: self.addressing,
                    speed: self.transfer_speed,
                }));
            }
        }
        Ok(Progress::Pending)
    }

    fn retry(&mut self, state: InitState) -> Result<(), Error> {
        self.polls = self.polls.saturating_add(1);
        if self.polls >= self.max_polls {
            return Err(Error::InitTimeout);
        }
        self.state = state;
        Ok(())
    }
}

const fn command(index: u8, argument: u32, response: Response) -> Action {
    Action::Command {
        command: Command::new(index, argument),
        response,
    }
}

/// Description of a single- or multi-block read transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadPlan {
    command: Command,
    blocks: usize,
}

impl ReadPlan {
    /// Plan a read beginning at `first_block`.
    pub fn new(card: Card, first_block: u32, blocks: usize) -> Result<Self, Error> {
        if blocks == 0 {
            return Err(Error::EmptyTransfer);
        }
        Ok(Self {
            command: Command::new(
                if blocks == 1 { 17 } else { 18 },
                card.argument(first_block)?,
            ),
            blocks,
        })
    }

    /// Initial CMD17 or CMD18.
    pub const fn command(self) -> Command {
        self.command
    }

    /// Number of 512-byte data blocks expected.
    pub const fn blocks(self) -> usize {
        self.blocks
    }

    /// CMD12 required after a multi-block read.
    pub const fn stop(self) -> Option<Command> {
        if self.blocks > 1 {
            Some(Command::new(12, 0))
        } else {
            None
        }
    }
}

/// Description of a single- or multi-block write transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WritePlan {
    command: Command,
    blocks: usize,
}

impl WritePlan {
    /// Plan a write beginning at `first_block`.
    pub fn new(card: Card, first_block: u32, blocks: usize) -> Result<Self, Error> {
        if blocks == 0 {
            return Err(Error::EmptyTransfer);
        }
        Ok(Self {
            command: Command::new(
                if blocks == 1 { 24 } else { 25 },
                card.argument(first_block)?,
            ),
            blocks,
        })
    }

    /// Initial CMD24 or CMD25.
    pub const fn command(self) -> Command {
        self.command
    }

    /// Number of blocks written.
    pub const fn blocks(self) -> usize {
        self.blocks
    }

    /// Token preceding a data block.
    pub const fn token(self) -> u8 {
        if self.blocks == 1 {
            DATA_START_BLOCK
        } else {
            WRITE_MULTIPLE_TOKEN
        }
    }

    /// Stop token required after a multi-block write.
    pub const fn stop_token(self) -> Option<u8> {
        if self.blocks > 1 {
            Some(STOP_TRAN_TOKEN)
        } else {
            None
        }
    }
}

/// Locate an R1 byte in a raw response window and return it with its offset.
pub fn parse_r1(input: &[u8]) -> Result<(u8, usize), Error> {
    input
        .iter()
        .position(|byte| byte & 0x80 == 0)
        .map(|offset| (input[offset], offset))
        .ok_or(Error::MissingResponse)
}

/// Validate an R1 response against `expected`.
pub fn expect_r1(input: &[u8], expected: u8) -> Result<usize, Error> {
    let (r1, offset) = parse_r1(input)?;
    if r1 == expected {
        Ok(offset)
    } else {
        Err(Error::Response(r1))
    }
}

/// Parse and CRC-check an SD data response, returning only its payload.
pub fn parse_data(input: &[u8], len: usize) -> Result<&[u8], Error> {
    let (r1, response) = parse_r1(input)?;
    if r1 != R1_READY && r1 != R1_IDLE {
        return Err(Error::Response(r1));
    }
    let tail = input.get(response + 1..).ok_or(Error::Truncated)?;
    let token = tail
        .iter()
        .position(|&byte| byte != 0xFF)
        .ok_or(Error::Truncated)?;
    if tail[token] != DATA_START_BLOCK {
        return Err(Error::DataToken(tail[token]));
    }
    let data = tail
        .get(token + 1..token + 1 + len)
        .ok_or(Error::Truncated)?;
    let crc = tail
        .get(token + 1 + len..token + 3 + len)
        .ok_or(Error::Truncated)?;
    validate_crc(data, u16::from_be_bytes([crc[0], crc[1]]))?;
    Ok(data)
}

/// Validate one data-start token.
pub const fn expect_data_token(token: u8) -> Result<(), Error> {
    if token == DATA_START_BLOCK {
        Ok(())
    } else {
        Err(Error::DataToken(token))
    }
}

/// Validate a payload against its received CRC16.
pub fn validate_crc(data: &[u8], received: u16) -> Result<(), Error> {
    let calculated = crc16(data);
    if received == calculated {
        Ok(())
    } else {
        Err(Error::Crc {
            received,
            calculated,
        })
    }
}

/// Validate a write response and the following busy interval.
pub fn parse_write_response(input: &[u8]) -> Result<(), Error> {
    let response = parse_write_token(input)?;
    if input[response + 1..].contains(&0xFF) {
        Ok(())
    } else {
        Err(Error::WriteBusy)
    }
}

/// Locate and validate a write data-response token.
pub fn parse_write_token(input: &[u8]) -> Result<usize, Error> {
    let response = input
        .iter()
        .position(|&byte| byte != 0xFF)
        .ok_or(Error::Truncated)?;
    if input[response] & 0x1F == 0x05 {
        Ok(response)
    } else {
        Err(Error::WriteRejected(input[response]))
    }
}

fn parse_register(input: &[u8]) -> Result<(u8, u32), Error> {
    let (r1, offset) = parse_r1(input)?;
    let data = input.get(offset + 1..offset + 5).ok_or(Error::Truncated)?;
    Ok((r1, u32::from_be_bytes([data[0], data[1], data[2], data[3]])))
}

fn parse_csd_size(csd: &[u8]) -> Result<u64, Error> {
    if csd.len() != 16 || csd[0] >> 6 != 1 {
        return Err(Error::UnsupportedCard);
    }
    let c_size = (u32::from(csd[7] & 0x3F) << 16) | (u32::from(csd[8]) << 8) | u32::from(csd[9]);
    Ok((u64::from(c_size) + 1) * 1024 * BLOCK_LEN as u64)
}

/// Perform the command CRC7 and append the mandatory end bit.
pub const fn crc7(data: &[u8]) -> u8 {
    let mut crc = 0u8;
    let mut i = 0;
    while i < data.len() {
        let mut byte = data[i];
        let mut bit = 0;
        while bit < 8 {
            crc <<= 1;
            if ((byte ^ crc) & 0x80) != 0 {
                crc ^= 0x09;
            }
            byte <<= 1;
            bit += 1;
        }
        i += 1;
    }
    (crc << 1) | 1
}

/// Perform the SD data-block CRC16.
pub fn crc16(data: &[u8]) -> u16 {
    let mut crc = 0u16;
    for &byte in data {
        crc = crc.rotate_left(8);
        crc ^= u16::from(byte);
        crc ^= (crc & 0xFF) >> 4;
        crc ^= crc << 12;
        crc ^= (crc & 0xFF) << 5;
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data_response<const N: usize>(data: &[u8; N]) -> std::vec::Vec<u8> {
        let mut response = std::vec![0xFF, 0, 0xFF, DATA_START_BLOCK];
        response.extend_from_slice(data);
        response.extend_from_slice(&crc16(data).to_be_bytes());
        response
    }

    #[test]
    fn frames_commands_with_spec_crc() {
        assert_eq!(Command::new(0, 0).frame(), [0x40, 0, 0, 0, 0, 0x95]);
        assert_eq!(Command::new(8, 0x1AA).frame(), [0x48, 0, 0, 1, 0xAA, 0x87]);
    }

    #[test]
    fn parses_and_checks_data_blocks() {
        let data = [0xA5; 16];
        let mut response = data_response(&data);
        assert_eq!(parse_data(&response, data.len()), Ok(data.as_slice()));
        response[5] ^= 1;
        assert!(matches!(
            parse_data(&response, data.len()),
            Err(Error::Crc { .. })
        ));
    }

    #[test]
    fn initializes_and_negotiates_high_speed_without_io() {
        let mut init = Init::new(true, 8);
        assert_eq!(init.action(), Some(Action::SetSpeed(Speed::Identification)));
        init.accept(&[]).unwrap();
        init.accept(&[]).unwrap();

        assert_eq!(init.action(), Some(command(0, 0, Response::R1)));
        init.accept(&[0xFF, R1_IDLE]).unwrap();
        init.accept(&[R1_IDLE]).unwrap();
        init.accept(&[R1_IDLE, 0, 0, 1, 0xAA]).unwrap();
        init.accept(&[R1_IDLE]).unwrap();
        init.accept(&[R1_IDLE]).unwrap();
        init.accept(&[R1_IDLE]).unwrap();
        init.accept(&[R1_READY]).unwrap();
        init.accept(&[R1_READY, 0xC0, 0, 0, 0]).unwrap();

        let mut csd = [0u8; 16];
        csd[0] = 0x40;
        csd[9] = 0x01;
        init.accept(&data_response(&csd)).unwrap();
        assert_eq!(init.action(), Some(Action::SetSpeed(Speed::Default)));
        init.accept(&[]).unwrap();

        let mut status = [0u8; SWITCH_STATUS_LEN];
        status[13] = 0x02;
        assert_eq!(
            init.action(),
            Some(command(6, CMD6_CHECK_HIGH_SPEED, Response::Data(64)))
        );
        init.accept(&data_response(&status)).unwrap();
        status[16] = 0x01;
        assert_eq!(
            init.action(),
            Some(command(6, CMD6_SWITCH_HIGH_SPEED, Response::Data(64)))
        );
        init.accept(&data_response(&status)).unwrap();
        assert_eq!(init.action(), Some(Action::SetSpeed(Speed::High)));
        init.accept(&[]).unwrap();
        assert_eq!(init.action(), Some(command(58, 0, Response::R3)));
        let Progress::Ready(card) = init.accept(&[R1_READY, 0xC0, 0, 0, 0]).unwrap() else {
            panic!("init did not finish");
        };
        assert_eq!(card.speed(), Speed::High);
        assert_eq!(card.addressing(), Addressing::Block);
        assert_eq!(card.size_bytes(), 2 * 1024 * BLOCK_LEN as u64);
    }

    #[test]
    fn plans_single_and_multi_block_operations() {
        let card = Card {
            size_bytes: 1 << 30,
            addressing: Addressing::Block,
            speed: Speed::High,
        };
        let one = ReadPlan::new(card, 7, 1).unwrap();
        assert_eq!(one.command(), Command::new(17, 7));
        assert_eq!(one.stop(), None);
        let many = ReadPlan::new(card, 7, 3).unwrap();
        assert_eq!(many.command(), Command::new(18, 7));
        assert_eq!(many.stop(), Some(Command::new(12, 0)));

        let write = WritePlan::new(card, 9, 2).unwrap();
        assert_eq!(write.command(), Command::new(25, 9));
        assert_eq!(write.token(), WRITE_MULTIPLE_TOKEN);
        assert_eq!(write.stop_token(), Some(STOP_TRAN_TOKEN));
    }

    #[test]
    fn validates_write_acceptance_and_busy_release() {
        assert_eq!(parse_write_response(&[0xFF, 0x05, 0, 0, 0xFF]), Ok(()));
        assert_eq!(
            parse_write_response(&[0x0B, 0xFF]),
            Err(Error::WriteRejected(0x0B))
        );
        assert_eq!(parse_write_response(&[0x05, 0, 0]), Err(Error::WriteBusy));
    }
}
