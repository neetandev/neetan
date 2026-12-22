//! The normal 7-Zip optimal parser and path reconstruction.

use super::{
    INFINITE_PRICE, LITERAL, LzmaEncoder, OPTIMUM_COUNT, extend_match, literal_state, match_length,
    match_state, repeat_state, select_repeat, short_repeat_state,
};

impl LzmaEncoder {
    /// Replace a path only when its price is strictly lower.
    fn offer(
        &mut self,
        position: usize,
        price: u32,
        length: usize,
        distance: u32,
        extra: usize,
    ) -> bool {
        if price >= self.optimum[position].price {
            return false;
        }
        let optimum = &mut self.optimum[position];
        optimum.price = price;
        optimum.length = length as u32;
        optimum.distance = distance;
        optimum.extra = extra as u16;
        true
    }

    /// Reconstruct the selected path with the reference extra-symbol rules.
    fn backward(&mut self, mut current: usize) -> (usize, u32) {
        let mut write = current + 1;
        self.optimum_end = write;
        loop {
            let optimum = self.optimum[current];
            let mut distance = optimum.distance;
            let mut length = optimum.length as usize;
            current -= length;
            if optimum.extra != 0 {
                write -= 1;
                self.optimum[write].length = length as u32;
                current -= usize::from(optimum.extra);
                length = usize::from(optimum.extra);
                if optimum.extra == 1 {
                    self.optimum[write].distance = distance;
                    distance = LITERAL;
                } else {
                    self.optimum[write].distance = 0;
                    length -= 1;
                    write -= 1;
                    self.optimum[write].distance = LITERAL;
                    self.optimum[write].length = 1;
                }
            }
            if current == 0 {
                self.optimum_current = write;
                return (length, distance);
            }
            write -= 1;
            self.optimum[write].distance = distance;
            self.optimum[write].length = length as u32;
        }
    }

    /// Select the first path and retain later path entries for subsequent calls.
    #[inline(never)]
    pub(super) fn get_optimum(&mut self, input: &[u8]) -> (usize, u32) {
        self.optimum_current = 0;
        self.optimum_end = 0;
        let main_length = if self.match_finder.input_position == self.position {
            self.read_matches(input)
        } else {
            self.longest_match
        };
        let available = self.available.min(273);
        if available < 2 {
            return (1, LITERAL);
        }
        let position = self.match_finder.input_position - 1;
        let repeated_distances = self.repeated_distances;
        let mut repeat_lengths = [0; 4];
        let mut maximum_repeat = 0;
        for index in 0..4 {
            let length = match_length(input, position, repeated_distances[index], available);
            repeat_lengths[index] = if length >= 2 { length } else { 0 };
            if repeat_lengths[index] > repeat_lengths[maximum_repeat] {
                maximum_repeat = index;
            }
            if length == 273 {
                break;
            }
        }
        if repeat_lengths[maximum_repeat] >= 32 {
            let length = repeat_lengths[maximum_repeat];
            self.match_finder.skip(input, length - 1);
            return (length, maximum_repeat as u32);
        }
        if main_length >= 32 {
            let distance = self.matches[self.match_count - 1].distance + 4;
            self.match_finder.skip(input, main_length - 1);
            return (main_length, distance);
        }
        let current_byte = input[position];
        let match_byte = input[position - repeated_distances[0] as usize];
        let mut last = main_length.max(repeat_lengths[maximum_repeat]);
        if last < 2 && current_byte != match_byte {
            return (1, LITERAL);
        }
        self.optimum[0].state = self.state as u16;
        self.optimum[0].repeated_distances = repeated_distances;
        let position_state = position & 3;
        let literal_price = self
            .prices
            .bit(self.models.is_match[self.state][position_state], 0)
            + self.prices.literal(
                &self.models,
                input[position - 1],
                current_byte,
                if self.state < 7 {
                    None
                } else {
                    Some(match_byte)
                },
            );
        self.optimum[1].price = literal_price;
        self.optimum[1].distance = LITERAL;
        self.optimum[1].extra = 0;
        self.optimum[1].length = 1;
        let match_price = self
            .prices
            .bit(self.models.is_match[self.state][position_state], 1);
        let repeat_match_price =
            match_price + self.prices.bit(self.models.is_repeat[self.state], 1);
        if match_byte == current_byte && repeat_lengths[0] == 0 {
            let price = repeat_match_price
                + self
                    .prices
                    .short_repeat(&self.models, self.state, position_state);
            self.offer(1, price, 1, 0, 0);
            if last < 2 {
                return (1, self.optimum[1].distance);
            }
        }
        for (index, &repeat_length) in repeat_lengths.iter().enumerate() {
            if repeat_length < 2 {
                continue;
            }
            let price = repeat_match_price
                + self
                    .prices
                    .repeat(&self.models, index, self.state, position_state);
            for length in (2..=repeat_length).rev() {
                self.offer(
                    length,
                    price + self.prices.repeat_lengths[position_state][length - 2],
                    length,
                    index as u32,
                    0,
                );
            }
        }
        let start_length = (repeat_lengths[0] + 1).max(2);
        if start_length <= main_length {
            let normal_price = match_price + self.prices.bit(self.models.is_repeat[self.state], 0);
            let mut offset = 0;
            while start_length > self.matches[offset].length as usize {
                offset += 1;
            }
            for length in start_length..=main_length {
                let distance = self.matches[offset].distance;
                let price = normal_price
                    + self.prices.lengths[position_state][length - 2]
                    + self.prices.distance(distance, length);
                self.offer(length, price, length, distance + 4, 0);
                if length == self.matches[offset].length as usize {
                    offset += 1;
                }
            }
        }
        let mut current = 0;
        loop {
            current += 1;
            if current == last {
                break;
            }
            if current >= OPTIMUM_COUNT - 64 {
                let mut best = current;
                let mut price = self.optimum[current].price;
                for (index, optimum) in self.optimum[..=last].iter().enumerate().skip(current + 1) {
                    if price >= optimum.price {
                        price = optimum.price;
                        best = index;
                    }
                }
                self.match_finder.skip(input, best - current);
                current = best;
                break;
            }
            let mut new_length = self.read_matches(input);
            if new_length >= 32 {
                self.longest_match = new_length;
                break;
            }
            let entry = self.optimum[current];
            let mut previous = current - entry.length as usize;
            let state;
            let mut repeated_distances;
            if entry.length == 1 {
                let previous_entry = self.optimum[previous];
                repeated_distances = previous_entry.repeated_distances;
                state = if entry.distance == 0 {
                    short_repeat_state(usize::from(previous_entry.state))
                } else {
                    literal_state(usize::from(previous_entry.state))
                };
            } else {
                if entry.extra != 0 {
                    previous -= usize::from(entry.extra);
                    state = if entry.extra == 1 && entry.distance >= 4 {
                        7
                    } else {
                        8
                    };
                } else {
                    state = if entry.distance < 4 {
                        repeat_state(usize::from(self.optimum[previous].state))
                    } else {
                        match_state(usize::from(self.optimum[previous].state))
                    };
                }
                repeated_distances = self.optimum[previous].repeated_distances;
                if entry.distance < 4 {
                    repeated_distances = select_repeat(repeated_distances, entry.distance as usize);
                } else {
                    repeated_distances.rotate_right(1);
                    repeated_distances[0] = entry.distance - 4 + 1;
                }
            }
            self.optimum[current].state = state as u16;
            self.optimum[current].repeated_distances = repeated_distances;
            let position = self.match_finder.input_position - 1;
            let current_byte = input[position];
            let match_byte = input[position - repeated_distances[0] as usize];
            let position_state = position & 3;
            let match_price = entry.price
                + self
                    .prices
                    .bit(self.models.is_match[state][position_state], 1);
            let mut literal_price = entry.price
                + self
                    .prices
                    .bit(self.models.is_match[state][position_state], 0);
            let mut next_is_literal = false;
            let next_entry = self.optimum[current + 1];
            if (next_entry.price < INFINITE_PRICE && match_byte == current_byte)
                || literal_price > next_entry.price
            {
                literal_price = 0;
            } else {
                literal_price += self.prices.literal(
                    &self.models,
                    input[position - 1],
                    current_byte,
                    if state < 7 { None } else { Some(match_byte) },
                );
                next_is_literal = self.offer(current + 1, literal_price, 1, LITERAL, 0);
            }
            let repeat_match_price = match_price + self.prices.bit(self.models.is_repeat[state], 1);
            let available_full = self.available.min(OPTIMUM_COUNT - 1 - current);
            let next_entry = self.optimum[current + 1];
            if state < 7
                && match_byte == current_byte
                && repeat_match_price < next_entry.price
                && (next_entry.length < 2 || next_entry.distance != 0)
            {
                let price = repeat_match_price
                    + self
                        .prices
                        .short_repeat(&self.models, state, position_state);
                if self.offer(current + 1, price, 1, 0, 0) {
                    next_is_literal = false;
                }
            }
            if available_full < 2 {
                continue;
            }
            let available = available_full.min(32);
            if !next_is_literal
                && literal_price != 0
                && match_byte != current_byte
                && available_full > 2
            {
                let distance = repeated_distances[0] as usize;
                if input[position + 1] == input[position - distance + 1]
                    && input[position + 2] == input[position - distance + 2]
                {
                    let limit = available_full.min(33);
                    let length = extend_match(
                        &input[position..position + limit],
                        &input[position - distance..position - distance + limit],
                        3,
                    );
                    let state_after_literal = literal_state(state);
                    let next_position_state = (position + 1) & 3;
                    let price = literal_price
                        + self.prices.repeat_zero(
                            &self.models,
                            state_after_literal,
                            next_position_state,
                        )
                        + self.prices.repeat_lengths[next_position_state][length - 3];
                    last = last.max(current + length);
                    self.offer(current + length, price, length - 1, 0, 1);
                }
            }
            let mut start_length = 2;
            for (index, &distance) in repeated_distances.iter().enumerate() {
                let length = match_length(input, position, distance, available);
                if length < 2 {
                    continue;
                }
                last = last.max(current + length);
                let price = repeat_match_price
                    + self
                        .prices
                        .repeat(&self.models, index, state, position_state);
                for next_length in (2..=length).rev() {
                    self.offer(
                        current + next_length,
                        price + self.prices.repeat_lengths[position_state][next_length - 2],
                        next_length,
                        index as u32,
                        0,
                    );
                }
                if index == 0 {
                    start_length = length + 1;
                }
                let limit = available_full.min(length + 1 + 32);
                let mut second_length = length + 3;
                let previous_position = position - distance as usize;
                if second_length <= limit
                    && input[position + second_length - 2]
                        == input[previous_position + second_length - 2]
                    && input[position + second_length - 1]
                        == input[previous_position + second_length - 1]
                {
                    let state_after_match = repeat_state(state);
                    let literal_position_state = (position + length) & 3;
                    let price = price
                        + self.prices.repeat_lengths[position_state][length - 2]
                        + self.prices.bit(
                            self.models.is_match[state_after_match][literal_position_state],
                            0,
                        )
                        + self.prices.literal(
                            &self.models,
                            input[position + length - 1],
                            input[position + length],
                            Some(input[previous_position + length]),
                        );
                    let next_position_state = (literal_position_state + 1) & 3;
                    let price = price
                        + self
                            .prices
                            .repeat_zero(&self.models, 5, next_position_state);
                    second_length = extend_match(
                        &input[position..position + limit],
                        &input[previous_position..previous_position + limit],
                        second_length,
                    );
                    let offset = current + second_length;
                    let tail_length = second_length - length - 1;
                    last = last.max(offset);
                    self.offer(
                        offset,
                        price + self.prices.repeat_lengths[next_position_state][tail_length - 2],
                        tail_length,
                        index as u32,
                        length + 1,
                    );
                }
            }
            if new_length > available {
                new_length = available;
                let mut offset = 0;
                while new_length > self.matches[offset].length as usize {
                    offset += 1;
                }
                self.matches[offset].length = new_length as u32;
                self.match_count = offset + 1;
            }
            if new_length >= start_length {
                let normal_price = match_price + self.prices.bit(self.models.is_repeat[state], 0);
                last = last.max(current + new_length);
                let mut offset = 0;
                while start_length > self.matches[offset].length as usize {
                    offset += 1;
                }
                let mut distance = self.matches[offset].distance;
                let mut slot = super::distance_slot(distance);
                for length in start_length..=new_length {
                    let price = normal_price
                        + self.prices.lengths[position_state][length - 2]
                        + self.prices.distance_with_slot(distance, length, slot);
                    self.offer(current + length, price, length, distance + 4, 0);
                    if length != self.matches[offset].length as usize {
                        continue;
                    }
                    let previous_position = position - distance as usize - 1;
                    let limit = available_full.min(length + 1 + 32);
                    let mut second_length = length + 3;
                    if second_length <= limit
                        && input[position + second_length - 2]
                            == input[previous_position + second_length - 2]
                        && input[position + second_length - 1]
                            == input[previous_position + second_length - 1]
                    {
                        second_length = extend_match(
                            &input[position..position + limit],
                            &input[previous_position..previous_position + limit],
                            second_length,
                        );
                        let state_after_match = match_state(state);
                        let literal_position_state = (position + length) & 3;
                        let price = price
                            + self.prices.bit(
                                self.models.is_match[state_after_match][literal_position_state],
                                0,
                            )
                            + self.prices.literal(
                                &self.models,
                                input[position + length - 1],
                                input[position + length],
                                Some(input[previous_position + length]),
                            );
                        let next_position_state = (literal_position_state + 1) & 3;
                        let price = price
                            + self
                                .prices
                                .repeat_zero(&self.models, 4, next_position_state);
                        let tail_length = second_length - length - 1;
                        last = last.max(current + second_length);
                        self.offer(
                            current + second_length,
                            price
                                + self.prices.repeat_lengths[next_position_state][tail_length - 2],
                            tail_length,
                            distance + 4,
                            length + 1,
                        );
                    }
                    offset += 1;
                    if offset < self.match_count {
                        distance = self.matches[offset].distance;
                        slot = super::distance_slot(distance);
                    }
                }
            }
        }
        for optimum in &mut self.optimum[1..=last] {
            optimum.price = INFINITE_PRICE;
        }
        self.backward(current)
    }
}
