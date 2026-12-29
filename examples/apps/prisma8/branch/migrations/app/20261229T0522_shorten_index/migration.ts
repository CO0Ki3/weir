#!/usr/bin/env -S node
import type { Contract as Start } from '../../snapshots/654255fbbd8ec5aff526161dd2ca88a39e704402f32cfdc1d5ad20d5ea9d4814/contract';
import startContract from '../../snapshots/654255fbbd8ec5aff526161dd2ca88a39e704402f32cfdc1d5ad20d5ea9d4814/contract.json' with { type: 'json' };
import type { Contract as End } from '../../snapshots/e384690e1c2bfec2928ba34ead1995e5d95c55920455a71491fd0aa91b2dc777/contract';
import endContract from '../../snapshots/e384690e1c2bfec2928ba34ead1995e5d95c55920455a71491fd0aa91b2dc777/contract.json' with { type: 'json' };
import { Migration, MigrationCLI } from '@prisma/orm-postgres/migration';

export default class M extends Migration<Start, End> {
  override readonly startContractJson = startContract;
  override readonly endContractJson = endContract;

  override get operations() {
    return [
      this.dropIndex({ schema: 'public', table: 'orders', index: 'idx_user_created' }),
      this.dropIndex({ schema: 'public', table: 'orders', index: 'orders_user_id_idx_6c952402' }),
      this.createIndex({
        schema: 'public',
        table: 'orders',
        index: 'idx_user',
        columns: ['user_id'],
      }),
    ];
  }
}

MigrationCLI.run(import.meta.url, M);
