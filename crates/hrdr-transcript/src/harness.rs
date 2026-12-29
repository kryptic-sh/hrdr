//! Agent harness identity and peer delivery shape.

use serde::{
    Deserialize,
    Serialize,
};
use std::fmt;
use std::io;
use std::str::FromStr;

/// Agent harness identity for cross-harness messaging.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Harness {
    #[default]
    Hrdr,
    Claude,
    Codex,
    Agy,
}

/// How a peer harness receives inbound peer messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryShape {
    /// The harness can wake a running or idle session immediately.
    Wake,
    /// The harness drains queued peer messages at the next prompt boundary.
    PromptBoundary,
}

impl Harness {
    /// Canonical wire string for this harness.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hrdr => "hrdr",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Agy => "agy",
        }
    }

    /// Whether peers of this harness wake immediately or drain at a prompt boundary.
    pub const fn delivery_shape(self) -> DeliveryShape {
        match self {
            Self::Hrdr | Self::Codex => DeliveryShape::Wake,
            Self::Claude | Self::Agy => DeliveryShape::PromptBoundary,
        }
    }
}

impl fmt::Display for Harness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Harness {
    type Err = io::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "hrdr" => Ok(Self::Hrdr),
            "claude" => Ok(Self::Claude),
            "codex" => Ok(Self::Codex),
            "agy" => Ok(Self::Agy),
            _ => Err(invalid(
                "unsupported harness; expected one of: hrdr, claude, codex, agy",
            )),
        }
    }
}

impl DeliveryShape {
    /// Canonical wire string for this delivery shape.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Wake => "wake",
            Self::PromptBoundary => "prompt_boundary",
        }
    }
}

impl fmt::Display for DeliveryShape {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn harness_and_delivery_shape_round_trip_cleanly() {
        for harness in [Harness::Hrdr, Harness::Claude, Harness::Codex, Harness::Agy] {
            assert_eq!(harness.as_str().parse::<Harness>().unwrap(), harness);
        }

        // Delivery shapes match the wake vs prompt-boundary split.
        assert_eq!(Harness::Hrdr.delivery_shape(), DeliveryShape::Wake);
        assert_eq!(Harness::Codex.delivery_shape(), DeliveryShape::Wake);
        assert_eq!(
            Harness::Claude.delivery_shape(),
            DeliveryShape::PromptBoundary
        );
        assert_eq!(Harness::Agy.delivery_shape(), DeliveryShape::PromptBoundary);
        assert_eq!(DeliveryShape::Wake.as_str(), "wake");
        assert_eq!(DeliveryShape::PromptBoundary.as_str(), "prompt_boundary");
        assert!("unknown".parse::<Harness>().is_err());
    }
}
