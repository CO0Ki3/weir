create table payments (
  id bigint not null auto_increment,
  paid_on date not null,
  account_id bigint not null,
  amount decimal(12, 2) not null,
  primary key (id, paid_on),
  key idx_account (account_id)
)
partition by range columns (paid_on) (
  partition p2024 values less than ('2025-01-01'),
  partition p2025 values less than ('2026-01-01'),
  partition p2026 values less than ('2027-01-01'),
  partition later values less than (maxvalue)
);
