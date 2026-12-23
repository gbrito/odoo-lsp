from odoo import _, models


class Query(models.Model):
    _name = "x.query"
    _table = "x_parcel"  # table:possible

    def query(self, cr, column_exists):
        # field_x_parcel__carrier is gone
        query = "SELECT id FROM x_parcel"  # table:possible
        query += " AND carrier = %s"  # carrier:possible
        total = "SUM(carrier) AS total"  # carrier:possible
        cr.execute(
            """
            select
                carrier -- carrier:possible
            from x_parcel -- table:possible
            """
        )
        column_exists(cr, "x_parcel", "carrier")  # carrier:possible table:possible
        self.env["x.log"].create({"name": _("Moved the table x_parcel, ask the carrier first")})
        return query, total
