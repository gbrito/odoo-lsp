class Order(models.Model):
    _inherit = "ref.order"

    def _compute_total(self):
        super()._compute_total()

    def double(self):
        view = self.env.ref("foo.view_order_form")
        return self.amount + self.env["ref.order"].search([]).amount
