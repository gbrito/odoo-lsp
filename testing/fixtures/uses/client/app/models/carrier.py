from odoo import fields, models


class Parcel(models.Model):
    _inherit = "x.parcel"
    _order = "sequence, carrier desc"  # carrier:possible
    _sql_constraints = [("carrier_uniq", "unique(carrier, name)", "One parcel for a carrier")]  # carrier:possible

    def _carriers(self):
        carrier = "the carrier of a parcel"
        self.env.cr.execute("SELECT id, carrier FROM x_parcel WHERE id = %s", [1])  # carrier:possible
        self.env.cr.execute("update x_parcel set carrier = null")  # carrier:possible
        return self.with_context(default_carrier=carrier)  # carrier:possible

    def cancel(self):
        return self.line_ids.cancel()


class Insured(models.Model):
    _name = "x.insured"
    _inherits = {"x.parcel": "parcel_id"}

    parcel_id = fields.Many2one("x.parcel")
    carrier = fields.Char()  # carrier:elsewhere

    def insure(self):
        return self.carrier or self.parcel_id.carrier  # carrier:elsewhere carrier:use
