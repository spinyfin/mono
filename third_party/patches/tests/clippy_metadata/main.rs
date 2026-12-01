fn main() {
    let _: u32 = fixture_macro::answer!();
    println!("{}", dependency::value());
}

#[cfg(test)]
mod tests {
    #[test]
    fn dependency_is_available() {
        assert_eq!(dependency::value(), 42);
    }
}
