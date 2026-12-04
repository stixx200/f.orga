import { Migration } from '@mikro-orm/migrations';

export class Migration20261204141354_swap_for extends Migration {

  override name = 'Migration20261204141354_swap_for';

  override up(): void {
    this.addSql("alter table \"clothing\".\"item\" add \"swap_for_id\" varchar(255) null;");
    this.addSql("create index \"item_swap_for_id_index\" on \"clothing\".\"item\" (\"swap_for_id\");");
  }

  override down(): void {
    this.addSql("drop index \"clothing\".\"item_swap_for_id_index\";");
    this.addSql("alter table \"clothing\".\"item\" drop column \"swap_for_id\";");
  }

}
