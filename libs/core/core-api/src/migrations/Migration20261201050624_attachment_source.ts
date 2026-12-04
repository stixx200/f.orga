import { Migration } from '@mikro-orm/migrations';

export class Migration20261201050624_attachment_source extends Migration {

  override name = 'Migration20261201050624_attachment_source';

  override up(): void {
    this.addSql("alter table \"core\".\"attachment\" add \"source\" text null;");
  }

  override down(): void {
    this.addSql("alter table \"core\".\"attachment\" drop column \"source\";");
  }

}
